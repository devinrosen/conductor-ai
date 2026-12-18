use super::*;

#[test]
fn agent_activity_len_empty() {
    let cache = DataCache::default();
    assert_eq!(cache.agent_activity_len(), 0);
    assert_eq!(cache.agent_activity_len(), cache.visual_rows().len());
}

#[test]
fn agent_activity_len_single_run() {
    let mut cache = DataCache {
        agent_events: vec![make_event("e1", "r1"), make_event("e2", "r1")],
        ..Default::default()
    };
    cache
        .agent_run_info
        .insert("r1".into(), (1, None, "2026-01-01T00:00:00Z".into()));
    assert_eq!(cache.agent_activity_len(), 2);
    assert_eq!(cache.agent_activity_len(), cache.visual_rows().len());
}

#[test]
fn agent_activity_len_multiple_runs() {
    let mut cache = DataCache {
        agent_events: vec![
            make_event("e1", "r1"),
            make_event("e2", "r1"),
            make_event("e3", "r2"),
        ],
        ..Default::default()
    };
    cache
        .agent_run_info
        .insert("r1".into(), (1, None, "2026-01-01T00:00:00Z".into()));
    cache
        .agent_run_info
        .insert("r2".into(), (2, None, "2026-01-01T00:01:00Z".into()));
    assert_eq!(cache.agent_activity_len(), 5);
    assert_eq!(cache.agent_activity_len(), cache.visual_rows().len());
}

#[test]
fn agent_activity_len_interleaved_runs() {
    let mut cache = DataCache {
        agent_events: vec![
            make_event("e1", "r1"),
            make_event("e2", "r2"),
            make_event("e3", "r1"),
        ],
        ..Default::default()
    };
    cache
        .agent_run_info
        .insert("r1".into(), (1, None, "2026-01-01T00:00:00Z".into()));
    cache
        .agent_run_info
        .insert("r2".into(), (2, None, "2026-01-01T00:01:00Z".into()));
    assert_eq!(cache.agent_activity_len(), 6);
    assert_eq!(cache.agent_activity_len(), cache.visual_rows().len());
}
