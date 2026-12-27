use super::*;

#[tokio::test]
async fn a_limit_needs_an_explicit_cancellable_job_in_the_same_chat(){
    let cockpit=Cockpit::with_codex();
    for agent in ["claude","codex"]{
        let (id,mut ws)=if agent=="codex"{cockpit.codex_chat().await}else{
            let mut ws=cockpit.chat(ID).await;
            idle_hello(&mut ws).await;
            (ID.to_owned(),ws)
        };
        prompt(&mut ws,"app",if agent=="codex"{"fail"}else{"usage exhausted"}).await;
        let frames=whole_run(&mut ws).await;
        assert_eq!(done(&frames),(true,false));
        assert!(frames.iter().any(|f|matches!(&f.event,ChatEvent::Error{message} if message.contains("usage limit"))));
        assert!(cockpit.jobs().await.is_empty());
        let mut wanted=once("Continue",now_ms()+600_000);
        wanted["agent"]=json!(agent);
        wanted["session_id"]=json!(id);
        let job=cockpit.save_job(wanted).await;
        assert_eq!(job.session_id.as_deref(),Some(id.as_str()));
        cockpit.job_request(Method::DELETE,&format!("/api/jobs/{}",job.id),Value::Null).await;
        assert!(cockpit.jobs().await.is_empty());
    }
}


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
