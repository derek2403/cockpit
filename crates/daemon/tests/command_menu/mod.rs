use super::*;

#[tokio::test]
async fn claude_advertises_commands_and_compacts_with_instructions(){
    let cockpit=Cockpit::start();
    let mut ws=cockpit.chat(ID).await;
    idle_hello(&mut ws).await;
    prompt(&mut ws,"app","/context").await;
    let frames=whole_run(&mut ws).await;
    assert!(text_of(&frames).contains("Files 200 tokens"));
    let list:Value=cockpit.json("/api/folders/app/commands/claude").await;
    assert!(list["my-skill"].is_string() && list["clear"].is_string());
    assert!(list["shell"].is_null() && list["__internal"].is_null());
    prompt(&mut ws,"app","/compact keep tests").await;
    let frames=whole_run(&mut ws).await;
    assert_eq!(contexts(&frames)[0].0,333);
}

#[tokio::test]
async fn codex_commands_attach_enabled_skills_and_compact_the_same_chat(){
    let cockpit=Cockpit::with_codex();
    let list:Value=cockpit.json("/api/folders/app/commands/codex").await;
    assert_eq!(list["audit"],"Check the tree");
    assert!(list["off"].is_null());
    let (_,mut ws)=cockpit.codex_chat().await;
    for text in ["/audit folder","/not-here","/compact"]{
        prompt(&mut ws,"app",text).await;
        let frames=whole_run(&mut ws).await;
        assert_eq!(done(&frames),(false,false));
        if text=="/compact" {assert_eq!(contexts(&frames),[(345,Some(2000))]);}
    }
}
