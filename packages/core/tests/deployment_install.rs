//! The positive path: an installed store really feeds the crate.
//!
//! This lives in its own integration test binary because `deployment::install`
//! writes a process-global `OnceLock`: installing inside the unit-test process
//! would permanently occupy it and make the "nothing installed" controls lie.
//! A separate binary is a separate process, so the installation here is honest
//! and the unit tests **never** see an installed store.
//!
//! Review R2's S3: a mutant that made `from_deployment()` ignore the installed
//! store survived the suite, because every existing test proved the *negative*
//! direction (no store → defaults) and none proved the positive one.
//! MUT:from_deployment-ignores-store.

use plana_core::constants::{RuntimeTuningConfig, StorageLifecycleConfig};
use plana_core::deployment;

#[test]
fn an_installed_store_feeds_from_deployment() {
    let dir = std::env::temp_dir().join("plana-core-deployment-install");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let path = dir.join("plana.toml");
    std::fs::write(
        &path,
        "[plana]\n\
         cache_ttl_secs = \"1800\"\n\
         cache_max_size = \"4242\"\n\
         batch_default_size = \"7\"\n\
         conversation_ttl_days = \"11\"\n",
    )
    .expect("write");

    // Point the boot root at the file, then load and install — the one and
    // only installation this process ever performs.
    // SAFETY: this binary runs a single test, so there is no concurrent reader.
    unsafe {
        std::env::set_var(deployment::CONFIG_ENV, &path);
    }
    let store = deployment::load().expect("load");
    assert!(
        deployment::install(store).is_none(),
        "a fresh process must accept the first install"
    );

    // After: the values come from the file.
    let tuning = RuntimeTuningConfig::from_deployment();
    assert_eq!(
        tuning.cache_ttl_secs, 1800,
        "cache_ttl_secs must come from the installed store"
    );
    assert_eq!(tuning.cache_max_size, 4242);
    assert_eq!(tuning.batch_default_size, 7);
    // An unset key still keeps its default.
    assert_eq!(tuning.cache_default_size, 1000);

    let lifecycle = StorageLifecycleConfig::from_deployment();
    assert_eq!(
        lifecycle.conversation_ttl_days, 11,
        "conversation_ttl_days must come from the installed store"
    );

    // A legacy environment variable still cannot override the file.
    // SAFETY: this test process is this binary's only test.
    unsafe {
        std::env::set_var("CACHE_TTL_SECS", "9999");
    }
    assert_eq!(
        RuntimeTuningConfig::from_deployment().cache_ttl_secs,
        1800,
        "the file wins, and the legacy variable does nothing"
    );
    unsafe {
        std::env::remove_var("CACHE_TTL_SECS");
    }
}
