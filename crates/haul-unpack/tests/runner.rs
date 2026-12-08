//! The real runner against a stand-in for baler: a shell script, never baler itself.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::os::unix::fs::PermissionsExt as _;

use haul_unpack::{Invocation, ProcessRunner, Runner as _, Secret};

/// A stand-in for baler: a shell script, run with HOME pointed at a temporary folder.
#[tokio::test]
async fn runs_a_fake_and_passes_the_password_by_environment() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let script = dir.path().join("baler");
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"args:$*\" >&2\necho \"pw:$BALER_PASSWORD home:$HOME\" >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let runner = ProcessRunner { env: vec![("HOME".into(), dir.path().as_os_str().to_owned())] };
    let call = Invocation {
        program: script,
        args: vec!["x".into(), "a.zip".into()],
        env: vec![("BALER_PASSWORD".into(), Secret::new("s3cret"))],
    };
    let ran = runner.run(call).await.unwrap();
    assert!(!ran.success);
    assert!(ran.stderr.contains("args:x a.zip"));
    assert!(ran.stderr.contains("pw:s3cret"));
    assert!(ran.stderr.contains(&format!("home:{}", dir.path().display())));
}
