use super::*;

#[test]
fn idle_limit_retires_oldest_sessions_and_preserves_active_queries() {
    let fixtures = (0..MAX_IDLE_SESSIONS + 3)
        .map(|_| Fixture::new())
        .collect::<Vec<_>>();
    let cache = manually_reaped_cache();
    let (_active_lock, active) = fixtures[0].read(&cache);
    let active_session = Arc::downgrade(&active.session);
    let mut sessions = Vec::new();
    for (index, fixture) in fixtures.iter().enumerate().skip(1) {
        let (home_lock, lease) = fixture.read(&cache);
        sessions.push(Arc::downgrade(&lease.session));
        drop(lease);
        drop(home_lock);
        let slot =
            Arc::clone(&lock(&cache.owner.inner.state).entries[fixture.layout.storage_dir()]);
        lock(&slot.entry)
            .as_mut()
            .expect("cached session")
            .last_used = Instant::now()
            .checked_sub(Duration::from_secs(
                u64::try_from(fixtures.len() - index).expect("age"),
            ))
            .expect("idle timestamp");
    }
    cache.owner.inner.reap(Instant::now());
    assert_eq!(
        lock(&cache.owner.inner.state).entries.len(),
        MAX_IDLE_SESSIONS + 1
    );
    assert_eq!(sessions[0].strong_count(), 0);
    assert_eq!(sessions[1].strong_count(), 0);
    assert!(
        sessions[2..]
            .iter()
            .all(|session| session.strong_count() == 1)
    );
    assert_eq!(active_session.strong_count(), 2);
    let (home_lock, reopened) = fixtures[1].read(&cache);
    assert!(!Weak::ptr_eq(
        &sessions[0],
        &Arc::downgrade(&reopened.session)
    ));
    assert_eq!(
        reopened
            .storage()
            .search_fts("orchard", 1, None)
            .expect("reopened search")
            .len(),
        1
    );
    drop(reopened);
    drop(home_lock);
    cache.owner.inner.reap(Instant::now());
    assert_eq!(sessions[2].strong_count(), 0);
    assert_eq!(
        active
            .storage()
            .search_fts("orchard", 1, None)
            .expect("active search")
            .len(),
        1
    );
    drop(active);
    cache.owner.inner.reap(Instant::now());
    assert_eq!(
        lock(&cache.owner.inner.state).entries.len(),
        MAX_IDLE_SESSIONS
    );
}
