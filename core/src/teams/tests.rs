use super::*;
use crate::teams::ingest::{self, Expect};
use sag_protocol::teams::Permissions;
use serde_json::json;

fn control() -> (tempfile::TempDir, std::sync::Arc<Control>) {
    let dir = tempfile::tempdir().unwrap();
    let control = Control::open(dir.path()).unwrap();
    (dir, control)
}

#[test]
fn team_creation_generates_a_uuid_and_a_working_directory() {
    let (dir, control) = control();
    let base = dir.path().join("teams");
    std::fs::create_dir_all(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let team = control.create_team("研发知识库", &base).unwrap();
    assert_eq!(team.id.len(), 36);
    assert!(team.root.starts_with(&base));
    assert!(team.root.is_dir());
    assert_eq!(team.root.file_name().unwrap().to_string_lossy(), team.id);
    let teams = control.list_teams().unwrap();
    assert_eq!(teams.len(), 1);
    assert_eq!(teams[0].name, "研发知识库");
}

#[test]
fn team_names_are_validated() {
    let (dir, control) = control();
    let base = dir.path().join("teams");
    assert!(control.create_team("  ", &base).is_err());
    assert!(control.create_team(&"x".repeat(101), &base).is_err());
    assert!(control.create_team("bad\nname", &base).is_err());
}

#[test]
fn team_keys_authenticate_and_carry_permissions() {
    let (_dir, control) = control();
    let team = control
        .create_team("team", &std::env::temp_dir().join("sag-team-test"))
        .unwrap();
    let (key, secret) = control
        .create_key(&team.id, "agent", Permissions { read: true, write: true, delete: false })
        .unwrap();
    assert!(secret.starts_with("sagt_"));
    assert!(!key.prefix.contains(&secret));
    let session = control.authenticate(&secret).unwrap().unwrap();
    assert_eq!(session.team_id, team.id);
    assert!(session.permissions.can_read());
    assert!(session.permissions.can_write());
    assert!(!session.permissions.can_delete());
    // A wrong secret never authenticates.
    assert!(control.authenticate(&format!("{secret}x")).unwrap().is_none());
    // The plaintext secret is never stored.
    assert!(!control
        .list_keys(&team.id)
        .unwrap()
        .iter()
        .any(|value| value.digest.windows(secret.as_bytes().len()).any(|w| w == secret.as_bytes())));
}

#[test]
fn disabled_and_deleted_keys_stop_authenticating() {
    let (_dir, control) = control();
    let base = std::env::temp_dir().join("sag-team-status-test");
    let team = control.create_team("team", &base).unwrap();
    let (key, secret) = control
        .create_key(&team.id, "agent", Permissions::read_only())
        .unwrap();
    assert!(control.authenticate(&secret).unwrap().is_some());
    control.set_key_status(&key.id, KeyStatus::Disabled).unwrap();
    assert!(control.authenticate(&secret).unwrap().is_none());
    control.set_key_status(&key.id, KeyStatus::Active).unwrap();
    assert!(control.authenticate(&secret).unwrap().is_some());
    control.set_key_status(&key.id, KeyStatus::Deleted).unwrap();
    assert!(control.authenticate(&secret).unwrap().is_none());
}

#[test]
fn archived_teams_stop_authenticating() {
    let (_dir, control) = control();
    let base = std::env::temp_dir().join("sag-team-archive-test");
    let team = control.create_team("team", &base).unwrap();
    let (_key, secret) = control
        .create_key(&team.id, "agent", Permissions::read_only())
        .unwrap();
    control.set_team_status(&team.id, TeamStatus::Archived).unwrap();
    assert!(control.authenticate(&secret).unwrap().is_none());
}

#[test]
fn admin_password_uses_pbkdf2_and_invalidates_sessions() {
    let (_dir, control) = control();
    assert!(!control.admin_password_configured().unwrap());
    assert!(!control.verify_admin_password("correct horse battery").unwrap());
    control.set_admin_password("correct horse battery").unwrap();
    assert!(control.admin_password_configured().unwrap());
    assert!(control.verify_admin_password("correct horse battery").unwrap());
    assert!(!control.verify_admin_password("wrong horse battery").unwrap());
    let (token, _) = control.create_admin_session().unwrap();
    assert!(control.validate_admin_session(&token).unwrap());
    control.set_admin_password("another strong password").unwrap();
    assert!(!control.validate_admin_session(&token).unwrap());
}

#[test]
fn pbkdf2_matches_the_reference_vectors() {
    // RFC 7914 style PBKDF2-HMAC-SHA256 vectors.
    assert_eq!(
        pbkdf2(b"password", b"salt", 1),
        hex("120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b")
    );
    assert_eq!(
        pbkdf2(b"password", b"salt", 2),
        hex("ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43")
    );
    assert_eq!(
        pbkdf2(b"password", b"salt", 4096),
        hex("c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a")
    );
}

fn hex(value: &str) -> Vec<u8> {
    (0..value.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&value[index..index + 2], 16).unwrap())
        .collect()
}

#[test]
fn path_validation_rejects_escapes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("team");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    for value in [
        "",
        "/etc/passwd",
        "../outside.md",
        "a/../../b.md",
        "C:\\Windows\\win.ini",
        "\\\\server\\share\\x.md",
        "a\u{0}b.md",
        "a\nb.md",
        "CON.md",
    ] {
        assert!(
            ingest::resolve_path(&root, value).is_err(),
            "path {value:?} must be rejected"
        );
    }
    let resolved = ingest::resolve_path(&root, "projects/a/report.md").unwrap();
    assert!(resolved.starts_with(&root));
    assert!(resolved.ends_with("projects/a/report.md"));
}

#[test]
fn path_validation_rejects_symbolic_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("team");
    std::fs::create_dir_all(&root).unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.md"), "secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    #[cfg(unix)]
    assert!(ingest::resolve_path(&root, "link/secret.md").is_err());
    #[cfg(unix)]
    assert!(ingest::resolve_path(&root, "link").is_err());
}

#[test]
fn base64_documents_decode() {
    let bytes = ingest::decode_document(Some("hello"), None).unwrap();
    assert_eq!(bytes, b"hello");
    let bytes = ingest::decode_document(None, Some("aGVsbG8=")).unwrap();
    assert_eq!(bytes, b"hello");
    assert!(ingest::decode_document(None, None).is_err());
    assert!(ingest::decode_document(None, Some("!!")).is_err());
}

#[test]
fn jobs_and_sources_are_recorded() {
    let (_dir, control) = control();
    let base = std::env::temp_dir().join("sag-team-job-test");
    let team = control.create_team("team", &base).unwrap();
    let (key, _) = control
        .create_key(&team.id, "agent", Permissions::read_only())
        .unwrap();
    let job = control
        .create_job(&team.id, &key.id, JobKind::File, "a/b.md")
        .unwrap();
    control
        .update_job(&job.id, JobStatus::Ready, Some("sha256:abc"), None)
        .unwrap();
    let stored = control.job(&job.id).unwrap().unwrap();
    assert_eq!(stored.status, JobStatus::Ready);
    assert_eq!(stored.revision.as_deref(), Some("sha256:abc"));
    assert!(stored.finished_at.is_some());
    control
        .upsert_source(&IngestSource {
            logical_path: "a/b.md".into(),
            team_id: team.id.clone(),
            kind: "url".into(),
            source_url: Some("https://example.com/a".into()),
            final_url: None,
            content_type: None,
            etag: None,
            last_modified: None,
            content_hash: None,
            fetched_at: None,
            status: "current".into(),
            error: None,
        })
        .unwrap();
    let source = control.source(&team.id, "a/b.md").unwrap().unwrap();
    assert_eq!(source.source_url.as_deref(), Some("https://example.com/a"));
    control.remove_source(&team.id, "a/b.md").unwrap();
    assert!(control.source(&team.id, "a/b.md").unwrap().is_none());
}

#[test]
fn audit_entries_record_management_actions() {
    let (_dir, control) = control();
    let base = std::env::temp_dir().join("sag-team-audit-test");
    let team = control.create_team("team", &base).unwrap();
    let entries = control.audit_entries(Some(&team.id), 10).unwrap();
    assert!(entries.iter().any(|entry| entry.action == "team.create"));
    let all = control.audit_entries(None, 100).unwrap();
    assert!(all.len() >= entries.len());
    assert!(serde_json::to_value(&all[0]).is_ok());
}

#[test]
fn key_permissions_require_at_least_one_grant() {
    let (_dir, control) = control();
    let base = std::env::temp_dir().join("sag-team-permission-test");
    let team = control.create_team("team", &base).unwrap();
    assert!(control
        .create_key(&team.id, "empty", Permissions::none())
        .is_err());
    assert!(control
        .create_key(&team.id, "write", Permissions { read: false, write: true, delete: false })
        .is_ok());
}

#[test]
fn expectation_variants_are_distinct() {
    assert!(matches!(Expect::default(), Expect::Any));
    assert!(matches!(Expect::Missing, Expect::Missing));
    assert!(matches!(Expect::Match("sha256:x".into()), Expect::Match(_)));
    let value = json!({"read": true});
    assert!(serde_json::from_value::<Permissions>(value).unwrap().can_read());
}
