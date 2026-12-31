//! `conductor-base`'s [`private_names`](conductor_base::private_names). The test here is the one
//! that needs [`RepoManager`](crate::repo::RepoManager); the others are beside the code.

pub use conductor_base::private_names::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::error::ConductorError;
    use crate::repo::RepoManager;

    #[test]
    fn guard_check_target_reads_registered_repos() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);
        mgr.register(
            "secret-ios",
            "/tmp/s",
            "git@github.com:acme/secret-ios.git",
            None,
        )
        .unwrap();
        mgr.register(
            "open-tool",
            "/tmp/o",
            "https://github.com/devco/open-tool",
            None,
        )
        .unwrap();
        let src = FixedVisibility::default()
            .with("acme/secret-ios", RepoVisibility::Private)
            .with("devco/open-tool", RepoVisibility::Public);
        let repos = mgr.list().unwrap();
        let guard = PrivateNamesGuard::new(&repos, &config, &src);
        let err = guard
            .check_target("open-tool", &["secret-ios"])
            .unwrap_err();
        assert!(matches!(err, ConductorError::PrivateNamesInText(_)));
        assert_eq!(
            guard.check_target("secret-ios", &["secret-ios"]).unwrap(),
            CheckOutcome::PrivateTarget
        );
        assert_eq!(
            guard.check_target("acme/secret-ios", &["x"]).unwrap(),
            CheckOutcome::PrivateTarget
        );
    }
}
