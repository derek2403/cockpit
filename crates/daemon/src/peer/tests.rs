use super::*;

#[test]
fn only_excess_wall_time_wakes_the_mac_and_the_wait_is_bounded() {
    let start = Instant::now();
    let mut clock = Clock {
        wall: 0,
        instant: start,
        generation: 0,
        pending: None,
        seen: 0,
        note: None,
    };
    let at = |s| start + Duration::from_secs(s);
    assert!(!clock.sample(80_000, at(80)));
    assert!(!clock.sample(120_000, at(90)));
    assert!(clock.sample(160_001, at(100)));
    assert!(clock.waiting(at(159)));
    assert!(!clock.waiting(at(160)));
}

#[test]
fn unknown_branches_split_even_with_different_parents() {
    let dir = tempfile::tempdir().unwrap();
    let branch = |name| {
        let path = dir.path().join(name);
        let first = host::switch(&path, None, HostKind::Mac, Phase::Active, None).unwrap();
        host::switch(
            &path,
            Some(&first.switch),
            HostKind::Server,
            Phase::Active,
            None,
        )
        .unwrap()
    };
    let a = branch("a");
    let b = branch("b");
    let split = reconcile(HostKind::Mac, Some(&a), b.clone()).unwrap();
    assert_eq!(split.phase, Phase::Split);
    assert_eq!(split.switch, a.switch);
    assert_eq!(split.split_with.as_ref(), Some(&b.switch));
    assert!(reconcile(HostKind::Mac, Some(&split), b).is_none());
}
