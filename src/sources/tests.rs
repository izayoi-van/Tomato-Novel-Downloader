use super::*;
use crate::{base_system::context::Config, download::downloader as dl};

const DEMO: &str = include_str!("../../examples/offline-demo.json");

#[test]
fn imported_source_lifecycle_and_paginated_download() -> Result<()> {
    let dir = tempfile::tempdir()?;
    init(dir.path());
    let source: Value = serde_json::from_str(DEMO)?;
    let mut bad = source.clone();
    bad["ruleContent"]["content"] = json!("@js:foo()");
    let stats = import(&json!([bad, source]).to_string())?;
    assert_eq!(stats["added"], 1);
    assert_eq!(stats["skipped"], 1);
    assert!(stats["errors"][0].as_str().unwrap().contains("JavaScript"));
    assert_eq!(import(DEMO)?["updated"], 1);
    let info = list()?;
    let source = info["items"][0]["id"].as_str().unwrap();
    let found = search("all", "纸舟")?;
    let bid = found["items"][0]["book_id"].as_str().unwrap();
    assert!(is_id(bid));
    assert_eq!(
        search(source, "https://demo.invalid/book")?["items"][0]["book_id"],
        bid
    );
    assert!(search("all", "https://other.example.com/book").is_err());
    let plan = plan(bid)?;
    assert_eq!(plan.chapters.len(), 3);
    assert_eq!(plan.meta.book_name.as_deref(), Some("夜航小记"));
    assert_eq!(plan.chapters[2].title, "第三章 到家");
    let mut config = Config::default();
    config.save_path = dir.path().to_string_lossy().into_owned();
    let mut manager = dl::init_manager_from_plan(&config, &plan)?;
    let mut reporter =
        crate::download::progress::make_reporter(&config, &plan.chapters, &plan.chapters, None);
    let res = download(
        &mut manager,
        &plan.chapters,
        Some(&plan._raw),
        &mut reporter,
        None,
    )?;
    assert_eq!(res.success, 3);
    let content = manager.downloaded[&plan.chapters[1].id].1.as_ref().unwrap();
    assert!(content.contains("桥洞里传来") && content.contains("金色的鱼鳞"));
    assert!(dl::pending_resume(&manager, &plan.chapters).is_empty());
    manage(source, "disable")?;
    assert!(store::find(bid).is_err());
    manage(source, "enable")?;
    assert!(store::find(bid).is_ok());
    manage(source, "delete")?;
    assert!(store::find(bid).is_err());
    assert_eq!(list()?["items"], json!([]));
    assert_eq!(import(DEMO)?["added"], 1);
    assert!(store::find(bid).is_ok());
    Ok(())
}

#[test]
fn imported_ids_are_paths_only_after_normalization() {
    assert!(!is_id("src_"));
    assert!(!is_id("src_../../file"));
    assert!(!is_id("src_1234567812345678123456781234567/"));
    assert_ne!(id("a:https://a.example/1"), id("b:https://a.example/1"));
}
