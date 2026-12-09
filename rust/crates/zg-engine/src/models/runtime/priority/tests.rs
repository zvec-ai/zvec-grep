use super::*;

const MAX_QUERY_BURST: NonZeroUsize = NonZeroUsize::new(256).expect("nonzero query burst");

#[test]
fn default_query_priority_does_not_force_expensive_document_batches() {
    let mut queue = PriorityQueue::default();
    queue.push(EmbeddingPurpose::Document, 0);
    for id in 1..=2 * MAX_QUERY_BURST.get() {
        queue.push(EmbeddingPurpose::Query, id);
        assert_eq!(queue.pop_eligible(|_| true), Some(id));
    }
    assert_eq!(queue.pop_eligible(|_| true), Some(0));
}

#[test]
fn ready_queries_precede_documents_and_preserve_fifo() {
    let mut queue = PriorityQueue::default();
    queue.push(EmbeddingPurpose::Document, 0);
    queue.push(EmbeddingPurpose::Query, 1);
    queue.push(EmbeddingPurpose::Query, 2);
    queue.push(EmbeddingPurpose::Document, 3);
    for expected in [1, 2, 0, 3] {
        assert_eq!(queue.pop_eligible(|_| true), Some(expected));
    }
    assert!(queue.is_empty());
}

#[test]
fn blocked_operations_leave_capacity_for_eligible_work() {
    let mut queue = PriorityQueue::default();
    queue.push(EmbeddingPurpose::Query, 1);
    queue.push(EmbeddingPurpose::Document, 2);
    queue.push(EmbeddingPurpose::Document, 3);
    assert_eq!(queue.pop_eligible(|id| *id == 3), Some(3));
    assert_eq!(queue.pop_eligible(|_| false), None);
    assert_eq!(queue.pop_eligible(|_| true), Some(1));
    assert_eq!(queue.pop_eligible(|_| true), Some(2));
}

#[test]
fn continuous_queries_cannot_starve_documents() {
    let mut queue = PriorityQueue::with_document_turns(MAX_QUERY_BURST);
    queue.push(EmbeddingPurpose::Document, 0);
    for id in 1..=MAX_QUERY_BURST.get() {
        queue.push(EmbeddingPurpose::Query, id);
        assert_eq!(queue.pop_eligible(|_| true), Some(id));
    }
    queue.push(EmbeddingPurpose::Query, MAX_QUERY_BURST.get() + 1);
    assert_eq!(queue.pop_eligible(|_| true), Some(0));
    assert_eq!(
        queue.pop_eligible(|_| true),
        Some(MAX_QUERY_BURST.get() + 1)
    );
}

#[test]
fn cancellation_preserves_survivor_order_and_clears_stale_fairness_debt() {
    let mut queue = PriorityQueue::with_document_turns(MAX_QUERY_BURST);
    queue.push(EmbeddingPurpose::Document, 0);
    for id in 1..=MAX_QUERY_BURST.get() {
        queue.push(EmbeddingPurpose::Query, id);
        assert_eq!(queue.pop_eligible(|_| true), Some(id));
    }
    assert_eq!(queue.remove_if(|id| *id == 0), [0]);
    queue.push(EmbeddingPurpose::Document, 7);
    queue.push(EmbeddingPurpose::Query, 8);
    queue.push(EmbeddingPurpose::Query, 9);
    queue.push(EmbeddingPurpose::Query, 10);
    assert_eq!(queue.remove_if(|id| *id == 9), [9]);
    assert_eq!(queue.pop_eligible(|_| true), Some(8));
    assert_eq!(queue.pop_eligible(|_| true), Some(10));
    assert_eq!(queue.pop_eligible(|_| true), Some(7));
}
