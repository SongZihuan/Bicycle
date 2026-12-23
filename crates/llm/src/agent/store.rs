//! SQLite-backed agent presets, behind the `store` feature.
//!
//! A profile bundles the system prompt, a model preference, the tool
//! allow/deny policy and the tool-round budget. The embedder owns the
//! `agents` table (the router creates it in `sessions.db`); this store only
//! reads and writes it. Session binding is likewise the embedder's concern.

use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::{Row, SqlitePool};

use super::profile::{
    AgentInput, AgentProfile, DEFAULT_AGENT_ID, ID_MAX_LEN, MAX_TOOL_ROUNDS, NAME_MAX_CHARS,
    PROMPT_MAX_CHARS,
};

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

fn short_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{nanos:x}").chars().take(8).collect()
}

/// Why an agent profile operation failed.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] sqlx::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("agent {0:?} not found")]
    NotFound(String),
    #[error("the default agent profile cannot be deleted")]
    Protected,
}

/// SQLite-backed profile store over the shared `sessions.db` pool.
#[derive(Debug, Clone)]
pub struct AgentStore {
    pool: SqlitePool,
}

impl AgentStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Every profile: the default one first, then by name.
    pub async fn list(&self) -> Result<Vec<AgentProfile>, AgentError> {
        let rows = sqlx::query(
            "SELECT id, name, description, system_prompt, model_id, allowed_tools,
                    denied_tools, max_tool_rounds, created_at, updated_at
             FROM agents
             ORDER BY (id = ?1) DESC, name COLLATE NOCASE, id",
        )
        .bind(DEFAULT_AGENT_ID)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(profile_from_row).collect()
    }

    pub async fn get(&self, id: &str) -> Result<Option<AgentProfile>, AgentError> {
        let row = sqlx::query(
            "SELECT id, name, description, system_prompt, model_id, allowed_tools,
                    denied_tools, max_tool_rounds, created_at, updated_at
             FROM agents WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(profile_from_row).transpose()
    }

    /// The profile for a session: the referenced one, else `default`, else an
    /// in-code fallback. A dangling reference never fails a turn.
    pub async fn effective(&self, id: Option<&str>) -> Result<AgentProfile, AgentError> {
        if let Some(id) = id
            && let Some(profile) = self.get(id).await?
        {
            return Ok(profile);
        }
        if let Some(profile) = self.get(DEFAULT_AGENT_ID).await? {
            return Ok(profile);
        }
        Ok(AgentProfile::fallback())
    }

    /// Insert a new profile; the id is generated when the client omits it.
    pub async fn create(&self, input: AgentInput) -> Result<AgentProfile, AgentError> {
        let id = match input.id {
            Some(id) => id,
            None => format!("agent-{}", short_id()),
        };
        validate_id(&id)?;
        if self.get(&id).await?.is_some() {
            return Err(AgentError::Invalid(format!(
                "agent id {id:?} already exists"
            )));
        }
        let now = now_unix_ms();
        let profile = AgentProfile {
            id,
            name: input.name.unwrap_or_default(),
            description: input.description.unwrap_or_default(),
            system_prompt: input.system_prompt.unwrap_or_default(),
            model_id: input.model_id,
            allowed_tools: input.allowed_tools.unwrap_or_default(),
            denied_tools: input.denied_tools.unwrap_or_default(),
            max_tool_rounds: input.max_tool_rounds.unwrap_or(4),
            created_at: now,
            updated_at: now,
        };
        let profile = normalize(profile)?;
        sqlx::query(
            "INSERT INTO agents (id, name, description, system_prompt, model_id,
                                 allowed_tools, denied_tools, max_tool_rounds,
                                 created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .bind(&profile.id)
        .bind(&profile.name)
        .bind(&profile.description)
        .bind(&profile.system_prompt)
        .bind(&profile.model_id)
        .bind(to_json(&profile.allowed_tools))
        .bind(to_json(&profile.denied_tools))
        .bind(profile.max_tool_rounds as i64)
        .bind(profile.created_at)
        .bind(profile.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(profile)
    }

    /// Apply a partial update; unknown ids are [`AgentError::NotFound`].
    pub async fn update(&self, id: &str, input: AgentInput) -> Result<AgentProfile, AgentError> {
        let mut profile = self
            .get(id)
            .await?
            .ok_or_else(|| AgentError::NotFound(id.to_owned()))?;
        if let Some(name) = input.name {
            profile.name = name;
        }
        if let Some(description) = input.description {
            profile.description = description;
        }
        if let Some(prompt) = input.system_prompt {
            profile.system_prompt = prompt;
        }
        if let Some(model_id) = input.model_id {
            profile.model_id = (!model_id.trim().is_empty()).then_some(model_id);
        }
        if let Some(allowed) = input.allowed_tools {
            profile.allowed_tools = allowed;
        }
        if let Some(denied) = input.denied_tools {
            profile.denied_tools = denied;
        }
        if let Some(rounds) = input.max_tool_rounds {
            profile.max_tool_rounds = rounds;
        }
        profile.updated_at = now_unix_ms();
        let profile = normalize(profile)?;
        sqlx::query(
            "UPDATE agents SET name = ?2, description = ?3, system_prompt = ?4,
                     model_id = ?5, allowed_tools = ?6, denied_tools = ?7,
                     max_tool_rounds = ?8, updated_at = ?9
             WHERE id = ?1",
        )
        .bind(&profile.id)
        .bind(&profile.name)
        .bind(&profile.description)
        .bind(&profile.system_prompt)
        .bind(&profile.model_id)
        .bind(to_json(&profile.allowed_tools))
        .bind(to_json(&profile.denied_tools))
        .bind(profile.max_tool_rounds as i64)
        .bind(profile.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(profile)
    }

    /// Delete a profile; sessions using it fall back to `default`.
    pub async fn delete(&self, id: &str) -> Result<bool, AgentError> {
        if id == DEFAULT_AGENT_ID {
            return Err(AgentError::Protected);
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE sessions SET agent_id = NULL WHERE agent_id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let changed = sqlx::query("DELETE FROM agents WHERE id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(changed > 0)
    }
}

/// Decode one row, turning the JSON tool lists back into vectors.
fn profile_from_row(row: sqlx::sqlite::SqliteRow) -> Result<AgentProfile, AgentError> {
    let allowed: String = row.try_get("allowed_tools")?;
    let denied: String = row.try_get("denied_tools")?;
    Ok(AgentProfile {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        system_prompt: row.try_get("system_prompt")?,
        model_id: row.try_get("model_id")?,
        allowed_tools: from_json(&allowed)?,
        denied_tools: from_json(&denied)?,
        max_tool_rounds: row.try_get::<i64, _>("max_tool_rounds")?.max(0) as usize,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn to_json(names: &[String]) -> String {
    serde_json::to_string(names).unwrap_or_else(|_| "[]".to_owned())
}

fn from_json(text: &str) -> Result<Vec<String>, AgentError> {
    serde_json::from_str(text)
        .map_err(|err| AgentError::Invalid(format!("stored tool list is not JSON: {err}")))
}

/// Trim, dedupe and validate the mutable fields of a profile.
fn normalize(mut profile: AgentProfile) -> Result<AgentProfile, AgentError> {
    validate_id(&profile.id)?;

    profile.name = profile.name.trim().to_owned();
    if profile.name.is_empty() {
        return Err(AgentError::Invalid("name is required".to_owned()));
    }
    if profile.name.chars().count() > NAME_MAX_CHARS {
        return Err(AgentError::Invalid(format!(
            "name is longer than {NAME_MAX_CHARS} characters"
        )));
    }
    profile.description = profile.description.trim().to_owned();
    if profile.system_prompt.chars().count() > PROMPT_MAX_CHARS {
        return Err(AgentError::Invalid(format!(
            "system_prompt is longer than {PROMPT_MAX_CHARS} characters"
        )));
    }
    profile.model_id = profile
        .model_id
        .map(|model| model.trim().to_owned())
        .filter(|model| !model.is_empty());
    profile.allowed_tools = normalize_tools(profile.allowed_tools)?;
    profile.denied_tools = normalize_tools(profile.denied_tools)?;
    if profile.max_tool_rounds > MAX_TOOL_ROUNDS {
        return Err(AgentError::Invalid(format!(
            "max_tool_rounds must be at most {MAX_TOOL_ROUNDS}"
        )));
    }
    Ok(profile)
}

fn validate_id(id: &str) -> Result<(), AgentError> {
    if id.is_empty() || id.len() > ID_MAX_LEN {
        return Err(AgentError::Invalid(format!(
            "id must be 1 to {ID_MAX_LEN} bytes"
        )));
    }
    if !id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(AgentError::Invalid(
            "id may only contain ASCII letters, digits, '-', '_' and '.'".to_owned(),
        ));
    }
    Ok(())
}

fn normalize_tools(tools: Vec<String>) -> Result<Vec<String>, AgentError> {
    let mut normalized: Vec<String> = Vec::new();
    for tool in tools {
        let tool = tool.trim().to_owned();
        if tool.is_empty() {
            continue;
        }
        if tool.chars().count() > 128 {
            return Err(AgentError::Invalid(format!(
                "tool name {tool:?} is longer than 128 characters"
            )));
        }
        if !normalized.contains(&tool) {
            normalized.push(tool);
        }
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE agents (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT NOT NULL,
                 system_prompt TEXT NOT NULL, model_id TEXT,
                 allowed_tools TEXT NOT NULL, denied_tools TEXT NOT NULL,
                 max_tool_rounds INTEGER NOT NULL,
                 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, agent_id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        for (id, name, rounds) in [("default", "默认助手", 0), ("tools", "工具助手", 4)] {
            sqlx::query(
                "INSERT INTO agents
                     (id, name, description, system_prompt, model_id,
                      allowed_tools, denied_tools, max_tool_rounds, created_at, updated_at)
                 VALUES (?1, ?2, '', '', NULL, '[]', '[]', ?3, 0, 0)",
            )
            .bind(id)
            .bind(name)
            .bind(rounds)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    async fn store() -> AgentStore {
        AgentStore::new(pool().await)
    }

    #[tokio::test]
    async fn seeded_profiles_are_listed_and_effective() {
        let agents = store().await;
        let profiles = agents.list().await.unwrap();
        assert_eq!(profiles[0].id, DEFAULT_AGENT_ID, "default comes first");
        assert!(profiles.iter().any(|profile| profile.id == "tools"));

        let default = agents.effective(None).await.unwrap();
        assert_eq!(default.id, DEFAULT_AGENT_ID);
        assert!(!default.tools_enabled());

        let tools = agents.effective(Some("tools")).await.unwrap();
        assert!(tools.tools_enabled());
        assert!(tools.policy().permits("read_file"));

        // Dangling references fall back instead of failing the turn.
        let missing = agents.effective(Some("gone")).await.unwrap();
        assert_eq!(missing.id, DEFAULT_AGENT_ID);
    }

    #[tokio::test]
    async fn create_update_delete_roundtrip() {
        let agents = store().await;
        let created = agents
            .create(AgentInput {
                id: Some("reviewer".into()),
                name: Some(" 代码审查 ".into()),
                system_prompt: Some("只审查，不改代码。".into()),
                allowed_tools: Some(vec!["read_file".into(), " read_file ".into(), "".into()]),
                max_tool_rounds: Some(3),
                ..AgentInput::default()
            })
            .await
            .unwrap();
        assert_eq!(created.name, "代码审查");
        assert_eq!(created.allowed_tools, vec!["read_file"]);
        assert_eq!(created.max_tool_rounds, 3);

        let listed = agents.get("reviewer").await.unwrap().unwrap();
        assert_eq!(listed, created);

        let updated = agents
            .update(
                "reviewer",
                AgentInput {
                    denied_tools: Some(vec!["kb_search".into()]),
                    max_tool_rounds: Some(MAX_TOOL_ROUNDS + 1),
                    ..AgentInput::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(updated, AgentError::Invalid(_)));

        let updated = agents
            .update(
                "reviewer",
                AgentInput {
                    denied_tools: Some(vec!["kb_search".into()]),
                    model_id: Some("".into()),
                    ..AgentInput::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.denied_tools, vec!["kb_search"]);
        assert_eq!(updated.model_id, None);

        assert!(agents.delete("reviewer").await.unwrap());
        assert!(agents.get("reviewer").await.unwrap().is_none());
        assert!(!agents.delete("reviewer").await.unwrap());
    }

    #[tokio::test]
    async fn invalid_and_protected_operations_are_rejected() {
        let agents = store().await;
        assert!(matches!(
            agents.delete(DEFAULT_AGENT_ID).await,
            Err(AgentError::Protected)
        ));
        assert!(matches!(
            agents
                .create(AgentInput {
                    id: Some("bad id!".into()),
                    name: Some("x".into()),
                    ..Default::default()
                })
                .await,
            Err(AgentError::Invalid(_))
        ));
        assert!(matches!(
            agents
                .create(AgentInput {
                    id: Some("empty".into()),
                    name: Some("  ".into()),
                    ..Default::default()
                })
                .await,
            Err(AgentError::Invalid(_))
        ));
        // Duplicate ids are rejected.
        assert!(matches!(
            agents
                .create(AgentInput {
                    id: Some(DEFAULT_AGENT_ID.into()),
                    name: Some("dup".into()),
                    ..Default::default()
                })
                .await,
            Err(AgentError::Invalid(_))
        ));
        assert!(matches!(
            agents.update("missing", AgentInput::default()).await,
            Err(AgentError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn deleting_a_profile_detaches_its_sessions() {
        let pool = pool().await;
        let agents = AgentStore::new(pool.clone());
        sqlx::query("INSERT INTO sessions (id, agent_id) VALUES ('s1', 'tools')")
            .execute(&pool)
            .await
            .unwrap();

        assert!(agents.delete("tools").await.unwrap());
        let agent_id: Option<String> =
            sqlx::query_scalar("SELECT agent_id FROM sessions WHERE id = 's1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(agent_id, None);
    }
}
