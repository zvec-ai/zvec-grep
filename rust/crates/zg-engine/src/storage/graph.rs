//! Facade: graph persistence lives in the `zg-graph` crate, shared with `zg-lite`.

// Graph contracts are read through this facade in tests and the relationship
// pipeline now lives in `zg-store`; keep the shared surface importable.
#[allow(unused_imports)]
pub(crate) use zg_graph::*;
