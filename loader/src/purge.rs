//! The host's purge: first in every block, delete expired entities found
//! through the `$expiresAt` index, from the purge cursor on, up to a budget.
//! See golemdb `docs/arkiv-tokenomics.md`, "Purge Budget".

use anyhow::{Context, Result, ensure};
use golemdb_api::{Api, BranchId, Budget, Database, QueryOp, RecordOp};

use crate::filters::{NO_CELLS, expires_at};
use crate::keys::Keys;
use crate::live::Live;
use crate::trace::Digest;

pub struct Purge {
    /// Most entities deleted per block.
    pub limit: u64,
    /// Limit of one query.
    pub page_size: u64,
    /// Read past the first page of an expiry block with `offset`.
    pub offset_paging: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Purged {
    pub entities: u64,
    pub queries: u64,
}

impl Purge {
    /// Purges on `branch`, the first thing in `block`. Queries read the
    /// parent's committed state, which the branch's deletes do not change, so
    /// each expiry block's query is a fixed list: it is read once, and the
    /// cursor moves past it only when that list held the whole expiry block.
    /// With `offset_paging`, further pages of the same committed list are read
    /// with `offset` while budget remains.
    #[expect(clippy::too_many_arguments)]
    pub fn run(
        &self,
        db: &Database,
        branch: BranchId,
        block: u64,
        cursor: &mut u64,
        live: &mut Live,
        keys: &Keys,
        input: &mut Digest,
    ) -> Result<Purged> {
        let mut budget = self.limit;
        let mut out = Purged::default();
        while *cursor <= block && budget > 0 {
            let term = *cursor;
            let mut offset = 0;
            let exhausted = loop {
                let query = QueryOp::from_filter(expires_at(term), Budget::Unlimited)
                    .only(NO_CELLS)
                    .limit(budget.min(self.page_size))
                    .offset(offset)
                    .with_total();
                let page = (db.query(None, query).into_result())
                    .with_context(|| format!("purge query for $expiresAt = {term}"))?;
                out.queries += 1;
                let total = page
                    .total_matched
                    .context("a query asked for its total has none")?;
                if offset == 0 {
                    let expected = live.expiries().at(term);
                    ensure!(
                        total == expected,
                        "block {block}: the index holds {total} entities with $expiresAt = \
                         {term}; the loader tracks {expected}"
                    );
                }
                for record in &page.records {
                    let n = (keys.entity(&record.key)).with_context(|| {
                        format!(
                            "purge of {term}: a key the loader never made: {:?}",
                            record.key
                        )
                    })?;
                    ensure!(
                        live.expiry(n) == Some(term),
                        "purge of {term}: entity {n} is tracked with expiry {:?}",
                        live.expiry(n)
                    );
                    (db.delete(branch, RecordOp::delete(record.key, Budget::Unlimited)))
                        .into_result()
                        .with_context(|| format!("purging entity {n}"))?;
                    input.delete(record.key);
                    live.remove(n)?;
                    budget -= 1;
                    out.entities += 1;
                }
                offset += page.records.len() as u64;
                if offset >= total {
                    break true;
                }
                ensure!(
                    !page.records.is_empty(),
                    "purge of {term}: an empty page at offset {offset} of {total}"
                );
                if !self.offset_paging || budget == 0 {
                    break false;
                }
            };
            if !exhausted {
                break;
            }
            *cursor += 1;
            live.advance_cursor(*cursor)?;
        }
        Ok(out)
    }
}
