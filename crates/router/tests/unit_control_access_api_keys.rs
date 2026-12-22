//! Unit tests extracted from `src/` module `control::access::api_keys`.
//! Source module: `control::access::api_keys`

use bicycle_protocol::time;
use bicycle_router::control::access::api_keys::*;
use sha2::Digest;

#[test]
fn minted_key_verifies_and_is_hashed_on_disk() {
    let store = ApiKeyStore::in_memory();
    let created = store
        .create(&CreateKeyRequest {
            name: Some("laptop".into()),
            ..CreateKeyRequest::default()
        })
        .unwrap();
    assert!(created.secret.starts_with(KEY_PREFIX));
    assert_eq!(created.key.name, "laptop");
    assert!(created.key.prefix.ends_with('…'));

    assert!(!store.allows_anonymous(), "minting a key locks the API");
    let principal = store.verify(&created.secret).expect("valid key");
    assert_eq!(principal.key_id, created.key.id);
    assert!(principal.allows(SCOPE_INFERENCE));
    assert!(store.verify("sk-bicycle-wrong").is_none());
    assert!(store.verify(&format!("{}x", created.secret)).is_none());

    let json = serde_json::to_string(&*store.lock()).unwrap();
    assert!(
        !json.contains(&created.secret),
        "the secret is never stored"
    );
    assert!(json.contains(&hash_secret(&created.secret)));
}

#[test]
fn scopes_are_enforced_per_key() {
    let store = ApiKeyStore::in_memory();
    let created = store
        .create(&CreateKeyRequest {
            scopes: Some(vec![SCOPE_CONVERSATIONS.into()]),
            ..CreateKeyRequest::default()
        })
        .unwrap();
    let principal = store.verify(&created.secret).unwrap();
    assert!(principal.allows(SCOPE_CONVERSATIONS));
    assert!(!principal.allows(SCOPE_INFERENCE));

    assert!(matches!(
        store.create(&CreateKeyRequest {
            scopes: Some(vec!["admin".into()]),
            ..CreateKeyRequest::default()
        }),
        Err(ApiKeyError::UnknownScope(_))
    ));
}

#[test]
fn disabled_expired_and_deleted_keys_fail() {
    let store = ApiKeyStore::in_memory();
    let created = store
        .create(&CreateKeyRequest {
            expires_at: Some(time::now_unix() + 1000),
            ..CreateKeyRequest::default()
        })
        .unwrap();
    assert!(store.verify(&created.secret).is_some());

    store
        .update(
            &created.key.id,
            &UpdateKeyRequest {
                enabled: Some(false),
                ..UpdateKeyRequest::default()
            },
        )
        .unwrap();
    assert!(store.verify(&created.secret).is_none());

    store
        .update(
            &created.key.id,
            &UpdateKeyRequest {
                enabled: Some(true),
                expires_at: Some(Some(1)),
                ..UpdateKeyRequest::default()
            },
        )
        .unwrap();
    assert!(store.verify(&created.secret).is_none(), "expired");

    assert!(store.delete(&created.key.id).unwrap());
    assert!(store.verify(&created.secret).is_none());
    assert!(!store.delete(&created.key.id).unwrap());
    // Deleting the last key does not silently reopen the API.
    assert!(!store.allows_anonymous());
}

#[test]
fn rotation_invalidates_the_old_secret() {
    let store = ApiKeyStore::in_memory();
    let created = store.create(&CreateKeyRequest::default()).unwrap();
    let rotated = store.rotate(&created.key.id).unwrap().unwrap();
    assert_ne!(rotated.secret, created.secret);
    assert!(store.verify(&created.secret).is_none());
    assert!(store.verify(&rotated.secret).is_some());
    assert!(store.rotate("missing").unwrap().is_none());
}

#[test]
fn persists_across_reloads() {
    let dir = std::env::temp_dir().join(format!(
        "bicycle-api-keys-{}-{}",
        std::process::id(),
        time::now_unix()
    ));
    let store = ApiKeyStore::load_or_create(&dir).unwrap();
    let created = store.create(&CreateKeyRequest::default()).unwrap();
    drop(store);

    let reloaded = ApiKeyStore::load_or_create(&dir).unwrap();
    assert_eq!(reloaded.list().len(), 1);
    assert!(reloaded.verify(&created.secret).is_some());
    std::fs::remove_dir_all(dir).unwrap();
}
