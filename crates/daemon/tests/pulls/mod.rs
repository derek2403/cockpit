use super::{Cockpit, PermissionsExt, StatusCode, fs, json};
use protocol::PullRequest;
const ENDPOINT: &str = "app/changes/pull-request";

#[tokio::test]
async fn pull_request_uses_signed_in_gh_and_stdin_and_shows_both_kinds_of_check() {
    let (cockpit, app) = Cockpit::with_commit();
    app.git(&[
        "remote",
        "add",
        "origin",
        "https://example.invalid/project.git",
    ]);
    app.git(&["switch", "-qc", "feature"]);
    let bin = app.home.join("bin");
    fs::create_dir(&bin).unwrap();
    let gh = bin.join("gh");
    fs::write(&gh,r##"#!/bin/sh
set -eu
test "$GH_PROMPT_DISABLED" = 1
case "$1 $2" in
  'auth status') echo sensitive >&2; test -f "$HOME/signed" ;;
  'pr list')
    test "$3 $4" = '--head feature'
    if test -f "$HOME/body"; then
      echo '[{"number":19,"state":"OPEN","isDraft":false,"title":"Feature","url":"https://example.invalid/pull/19","statusCheckRollup":[{"name":"test","status":"COMPLETED","conclusion":"SUCCESS"},{"context":"ci","state":"PENDING"}]}]'
    else echo '[]'; fi ;;
  'pr create')
    test "$3 $4 $5 $6 $7 $8 $9 ${10}" = '--head feature --title Feature --body-file - --base main'
    cat >"$HOME/body" ;;
  *) exit 3 ;;
esac
"##).unwrap();
    fs::set_permissions(gh, fs::Permissions::from_mode(0o700)).unwrap();
    let create = json!({"branch":"feature","head":cockpit.changes().await.head,"base":"main","title":"Feature","body":"first\n$(false)\n"});
    type List = Option<Vec<PullRequest>>;
    assert_eq!(
        cockpit
            .get::<List>("unsafe/changes/pull-request")
            .await
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(cockpit.get::<List>(ENDPOINT).await.unwrap(), None);
    let (_, words) = cockpit.post::<bool>(ENDPOINT, &create).await.unwrap_err();
    assert!(!words.contains("sensitive"));
    fs::write(app.home.join("signed"), "").unwrap();
    assert_eq!(cockpit.get::<List>(ENDPOINT).await.unwrap(), Some(vec![]));
    let mut stale = create.clone();
    stale["head"] = json!("stale");
    assert_eq!(
        cockpit.post::<bool>(ENDPOINT, &stale).await.unwrap_err().0,
        StatusCode::CONFLICT
    );
    assert!(!app.home.join("body").exists());
    assert!(cockpit.post::<bool>(ENDPOINT, &create).await.unwrap());
    assert_eq!(
        fs::read_to_string(app.home.join("body")).unwrap(),
        "first\n$(false)\n"
    );
    let pr = cockpit
        .get::<List>(ENDPOINT)
        .await
        .unwrap()
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(pr.number, 19);
    assert_eq!(pr.checks[0].conclusion.as_deref(), Some("SUCCESS"));
    assert_eq!(pr.checks[1].name, "ci");
    assert_eq!(pr.checks[1].status, "PENDING");
}
