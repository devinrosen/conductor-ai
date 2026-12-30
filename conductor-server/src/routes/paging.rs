//! The paging rule of the run lists (`GET /api/workflows/runs`, `GET /api/agent/runs`), in one
//! place: a default `limit`, a most, and a default `offset`.

/// The number of runs a run list answers when it isn't given a `limit`.
pub(crate) const DEFAULT_RUNS_LIMIT: usize = 50;
/// The most runs a run list answers, whatever its `limit`.
pub(crate) const MAX_RUNS_LIMIT: usize = 500;

/// The page of a run list a request asks for, with the default and the clamp applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Page {
    /// [`DEFAULT_RUNS_LIMIT`] when none was given, otherwise clamped to 1..=[`MAX_RUNS_LIMIT`].
    pub limit: usize,
    /// 0 when none was given.
    pub offset: usize,
}

impl Page {
    /// The page for a request's `limit` and `offset` query parameters.
    pub(crate) fn from_query(limit: Option<usize>, offset: Option<usize>) -> Self {
        Self {
            limit: limit.unwrap_or(DEFAULT_RUNS_LIMIT).clamp(1, MAX_RUNS_LIMIT),
            offset: offset.unwrap_or(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_default_and_clamp() {
        assert_eq!(
            Page::from_query(None, None),
            Page {
                limit: 50,
                offset: 0
            }
        );
        assert_eq!(Page::from_query(Some(10_000), None).limit, 500);
        assert_eq!(Page::from_query(Some(0), None).limit, 1);
        assert_eq!(Page::from_query(Some(20), Some(7)).limit, 20);
        assert_eq!(Page::from_query(Some(20), Some(7)).offset, 7);
    }
}
