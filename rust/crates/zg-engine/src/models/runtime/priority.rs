//! Ready-work ordering shared by native backends. Resource ownership stays with
//! the backend: selecting a request must reserve its capacity in the same critical section.
use std::{collections::VecDeque, num::NonZeroUsize};

use crate::domain::model::EmbeddingPurpose;

pub(crate) struct PriorityQueue<T> {
    queries: VecDeque<T>,
    documents: VecDeque<T>,
    query_burst: usize,
    query_burst_limit: Option<NonZeroUsize>,
}

impl<T> Default for PriorityQueue<T> {
    fn default() -> Self {
        Self {
            queries: VecDeque::new(),
            documents: VecDeque::new(),
            query_burst: 0,
            query_burst_limit: None,
        }
    }
}

impl<T> PriorityQueue<T> {
    /// Opt into bounded query bursts when the backend's native work units make
    /// document turns suitable. This bounds dispatches, not elapsed waiting time.
    /// The default preserves strict query priority, including for large batches.
    pub(crate) fn with_document_turns(query_burst_limit: NonZeroUsize) -> Self {
        Self {
            query_burst_limit: Some(query_burst_limit),
            ..Self::default()
        }
    }

    pub(crate) fn push(&mut self, purpose: EmbeddingPurpose, request: T) {
        match purpose {
            EmbeddingPurpose::Query => self.queries.push_back(request),
            EmbeddingPurpose::Document => self.documents.push_back(request),
        }
    }

    /// FIFO among eligible requests in each class. An operation at its limit
    /// must not prevent another operation from using otherwise idle capacity.
    pub(crate) fn pop_eligible(&mut self, mut reserve: impl FnMut(&T) -> bool) -> Option<T> {
        if self
            .query_burst_limit
            .is_some_and(|limit| self.query_burst >= limit.get())
            && let Some(index) = self.documents.iter().position(&mut reserve)
        {
            self.query_burst = 0;
            return self.documents.remove(index);
        }
        if let Some(index) = self.queries.iter().position(&mut reserve) {
            if let Some(limit) = self.query_burst_limit {
                self.query_burst = if self.documents.is_empty() {
                    0
                } else {
                    self.query_burst.saturating_add(1).min(limit.get())
                };
            }
            return self.queries.remove(index);
        }
        if let Some(index) = self.documents.iter().position(reserve) {
            self.query_burst = 0;
            return self.documents.remove(index);
        }
        None
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queries.is_empty() && self.documents.is_empty()
    }

    /// Retain queue allocations and survivor order; removed values are dropped
    /// by the caller, which may need to release its resource-state lock first.
    pub(crate) fn remove_if(&mut self, mut remove: impl FnMut(&T) -> bool) -> Vec<T> {
        let mut removed = Vec::new();
        for queue in [&mut self.queries, &mut self.documents] {
            for _ in 0..queue.len() {
                let item = queue.pop_front().expect("queued request");
                if remove(&item) {
                    removed.push(item);
                } else {
                    queue.push_back(item);
                }
            }
        }
        if self.documents.is_empty() {
            self.query_burst = 0;
        }
        removed
    }

    #[cfg(test)]
    pub(crate) fn len(&self, purpose: EmbeddingPurpose) -> usize {
        match purpose {
            EmbeddingPurpose::Query => self.queries.len(),
            EmbeddingPurpose::Document => self.documents.len(),
        }
    }
}

#[cfg(test)]
mod tests;
