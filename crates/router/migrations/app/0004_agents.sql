-- Agent profiles: reusable conversation presets bundling a system prompt,
-- a model preference, a tool allow/deny policy and a tool-round budget.
-- Sessions may reference one; NULL means the seeded `default` profile.
CREATE TABLE agents (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    description     TEXT NOT NULL DEFAULT '',
    system_prompt   TEXT NOT NULL DEFAULT '',
    model_id        TEXT,
    allowed_tools   TEXT NOT NULL DEFAULT '[]',
    denied_tools    TEXT NOT NULL DEFAULT '[]',
    max_tool_rounds INTEGER NOT NULL DEFAULT 4,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);

ALTER TABLE sessions ADD COLUMN agent_id TEXT;

-- Plain assistant: no tools, the historical behavior.
INSERT INTO agents
    (id, name, description, system_prompt, model_id,
     allowed_tools, denied_tools, max_tool_rounds, created_at, updated_at)
VALUES
    ('default', '默认助手', '普通对话，不执行工具', '', NULL,
     '[]', '[]', 0,
     CAST(strftime('%s', 'now') AS INTEGER) * 1000,
     CAST(strftime('%s', 'now') AS INTEGER) * 1000);

-- Tool-capable assistant: may read workspace files, query the knowledge base
-- and call any connected MCP tool.
INSERT INTO agents
    (id, name, description, system_prompt, model_id,
     allowed_tools, denied_tools, max_tool_rounds, created_at, updated_at)
VALUES
    ('tools', '工具助手', '可读取工作区文件、检索知识库并调用 MCP 工具', '', NULL,
     '["*"]', '[]', 4,
     CAST(strftime('%s', 'now') AS INTEGER) * 1000,
     CAST(strftime('%s', 'now') AS INTEGER) * 1000);
