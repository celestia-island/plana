//! The positive path for THIS module: an installed store feeds `value`, and a
//! secret key stays redacted through the plain accessor.
//!
//! Separate binary on purpose — same reason as plana-core's
//! `tests/deployment_install.rs`: `install` writes a process-global `OnceLock`,
//! and a unit-test installation would occupy it for every other test in this
//! process.

use kirino_config::ConfigStore;
use plana_config::deployment;

/// Both tests drive the SAME boot root (`PLANA_CONFIG`) in one process, and
/// cargo runs them in parallel — so each takes this lock around
/// set-var → load, and the lock is held to end of test. Without it the race
/// is real: a test would read whichever file the other test named — one test's path becomes the other's. comment-gate-ok: the guarded subject is test-process parallelism itself, which a source mutation cannot remove; the two tests in this binary are the exercising subjects and both hold the lock.
static CONFIG_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn an_installed_store_feeds_value_and_secrets_stay_redacted() {
    let dir = std::env::temp_dir().join("plana-config-deployment-install");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let path = dir.join("plana.toml");
    std::fs::write(
        &path,
        "[plana]\n\
         app_lang = \"en-US\"\n\
         proxy = \"proxy.example.test:3128\"\n\
         proxy_password = \"sentinel-3e7\"\n",
    )
    .expect("write");

    let _guard = CONFIG_ENV_LOCK.lock().expect("config env lock");
    // SAFETY: the lock above makes this test the only setter in the process.
    unsafe {
        std::env::set_var(deployment::CONFIG_ENV, &path);
    }
    let store = ConfigStore::builder()
        .schema(deployment::schema())
        .file_from_env(deployment::CONFIG_ENV)
        .load()
        .expect("load");
    assert!(
        deployment::install(store).is_none(),
        "a fresh process must accept the first install"
    );

    assert_eq!(
        deployment::value("plana.app_lang").as_deref(),
        Some("en-US")
    );
    assert_eq!(
        deployment::value("plana.proxy").as_deref(),
        Some("proxy.example.test:3128")
    );
    // The secret resolves through the secret accessor…
    assert_eq!(
        deployment::value("plana.proxy_password").as_deref(),
        Some("sentinel-3e7")
    );
    // …but the store's plain accessor must not surface it.
    assert!(
        deployment::store()
            .unwrap()
            .plain("plana.proxy_password")
            .is_none()
    );
    unsafe {
        std::env::remove_var(deployment::CONFIG_ENV);
    }
}

/// The merge the module docs describe: one file carrying BOTH this module's
/// keys and plana-core's tuning keys loads through one merged schema. This
/// test lives here rather than in plana-config's unit tests because the merge
/// needs core-shaped arguments (`plana_core::deployment::schema().keys()` — the
/// dependency direction is plana-core → plana-config — so the argument is
/// hand-built to the same shape instead of imported.
#[test]
fn load_merged_accepts_a_core_shaped_key_family() {
    let dir = std::env::temp_dir().join("plana-config-deployment-merge");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let path = dir.join("plana.toml");
    std::fs::write(
        &path,
        "[plana]\n\
         app_lang = \"en-US\"\n\
         cache_ttl_secs = \"600\"\n",
    )
    .expect("write");
    let _guard = CONFIG_ENV_LOCK.lock().expect("config env lock");
    // SAFETY: the lock above makes this test the only setter in the process.
    unsafe {
        std::env::set_var(deployment::CONFIG_ENV, &path);
    }
    let extra = vec![kirino_config::KeySpec::plain("plana.cache_ttl_secs")];
    let store = deployment::load_merged(extra).expect("the merged schema accepts both families");
    assert_eq!(store.plain("plana.app_lang").as_deref(), Some("en-US"));
    assert_eq!(store.plain("plana.cache_ttl_secs").as_deref(), Some("600"));
    unsafe {
        std::env::remove_var(deployment::CONFIG_ENV);
    }
}
