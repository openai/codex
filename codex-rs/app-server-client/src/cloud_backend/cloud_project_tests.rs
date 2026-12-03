#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn github_origins_are_normalized_without_credentials_or_query_strings() {
    for origin in [
        "git@github.com:Org/Repo.git",
        "ssh://git@github.com/Org/Repo.git",
        "https://user:password@github.com/Org/Repo.git?token=secret#fragment",
    ] {
        let project = github_project(origin).unwrap();
        assert_eq!(
            (project.name, project.origin_urls),
            (
                "repo".to_owned(),
                vec!["https://github.com/org/repo".to_owned()]
            ),
        );
    }
}

#[test]
fn unsupported_or_non_repository_origins_leave_the_thread_blank() {
    for origin in [
        "/local/repository",
        "github.com/org/repo",
        "https://git.example.com/org/repo",
        "http://ssh.github.com:443/org/repo.git",
        "ssh://git@ssh.github.com:8443/org/repo.git",
        "https://github.com/org",
        "https://github.com/org/repo/tree/main",
        "https://github.com/org/repo%2fother",
    ] {
        assert!(
            github_project(origin).is_none(),
            "unexpected origin: {origin}"
        );
    }
}
