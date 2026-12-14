//! One bounded page from each namespace. Both resume after the last logical
//! result, so local keys never consume the remainder of an origin page.

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, Transaction, params};

use super::{EpochMillis, Facts, MetadataDatabase, OperationError, corrupt};
use crate::metadata::listing::token::{Cursor, Scope};
use crate::metadata::namespace::{common_prefix, successor};
use crate::metadata::token::invalid_token;
use crate::object::{ListObjectsRequest, ListedObject, ObjectPage};

enum Item {
    Object(ListedObject),
    Prefix,
    Quarantined,
}

pub(crate) struct Page {
    items: BTreeMap<String, Item>,
    pub after: Option<String>,
    scope: Scope,
}

impl Page {
    pub(crate) fn merge(&mut self, contents: Vec<ListedObject>, prefixes: Vec<String>) {
        for object in contents {
            self.items
                .entry(object.key.clone())
                .or_insert(Item::Object(object));
        }

        for prefix in prefixes {
            self.items.entry(prefix).or_insert(Item::Prefix);
        }
    }

    pub(crate) fn finish(self, limit: usize) -> Result<ObjectPage, OperationError> {
        let mut output = ObjectPage::default();

        if limit == 0 {
            return Ok(output);
        }

        let more = self.items.len() > limit;

        for (index, (key, item)) in self.items.into_iter().take(limit).enumerate() {
            if more && index + 1 == limit {
                output.next_continuation_token = Some(
                    self.scope
                        .encode(&Cursor::Exclusive(key.as_bytes().to_vec()))?,
                );
            }

            match item {
                Item::Object(object) => output.contents.push(object),
                Item::Prefix => output.common_prefixes.push(key),
                Item::Quarantined => return Err(corrupt()),
            }
        }

        Ok(output)
    }
}

impl MetadataDatabase {
    pub(crate) fn local_page(
        &mut self,
        request: &ListObjectsRequest,
        offline: bool,
    ) -> Result<Page, OperationError> {
        self.read(|tx| {
            // The store ID already binds one immutable bucket. Scope the
            // namespace portion of the token to the selected view.
            let view = if offline {
                *b"s3-offline-view1"
            } else {
                *b"s3-online-view-1"
            };

            let scope = Scope::load(tx, view, request)?;

            let after = match scope.decode(request.continuation_token.as_deref())? {
                Some(Cursor::Exclusive(bytes)) => {
                    Some(String::from_utf8(bytes).map_err(|_| invalid_token())?)
                }
                Some(Cursor::Inclusive(_)) => return Err(invalid_token()),
                None => request.start_after.clone(),
            };

            let mut page = Page {
                items: BTreeMap::new(),
                after,
                scope,
            };

            let limit = usize::try_from(request.max_keys.get()).map_err(|_| corrupt())?;

            if limit == 0 {
                return Ok(page);
            }

            let prefix = request.prefix.as_deref().unwrap_or_default();

            let delimiter = request
                .delimiter
                .as_deref()
                .filter(|value| !value.is_empty());

            let mut lower = prefix.as_bytes().to_vec();

            if let Some(after) = &page.after
                && after.as_str() >= prefix
            {
                lower = after.as_bytes().to_vec();
                lower.push(0);
            }

            let mut keys = tx.prepare_cached(
                "SELECT key FROM local_objects WHERE key >= ?1 AND (?2 OR priority = 0)
                 ORDER BY key LIMIT 1",
            )?;

            while page.items.len() <= limit {
                let key = keys
                    .query_row(params![lower, offline], |row| row.get::<_, Vec<u8>>(0))
                    .optional()?;

                let Some(bytes) = key else { break };
                let key = String::from_utf8(bytes).map_err(|_| corrupt())?;

                if !key.starts_with(prefix) {
                    break;
                }

                let (id, quarantined) = super::selected(tx, &key, offline)?.ok_or_else(corrupt)?;
                lower = key.as_bytes().to_vec();
                lower.push(0);

                if offline && quarantined {
                    continue;
                }

                if let Some(group) = common_prefix(&key, prefix, delimiter) {
                    lower = successor(group.as_bytes()).ok_or_else(corrupt)?;

                    if page.after.as_deref().is_none_or(|after| group > after) {
                        page.items.insert(group.to_owned(), Item::Prefix);
                    }

                    continue;
                }

                // Keep a damaged submission ahead of an origin duplicate.
                // Fail only if this key actually lands on the merged page.
                let item = if quarantined {
                    Item::Quarantined
                } else {
                    Item::Object(listed(tx, &key, id)?)
                };

                page.items.insert(key, item);
            }

            Ok(page)
        })
    }
}

fn listed(
    tx: &Transaction<'_>,
    key: &str,
    id: crate::BlobId,
) -> Result<ListedObject, OperationError> {
    let mut statement = tx.prepare_cached(
        "SELECT b.byte_length, d.sha256, d.accepted_at_ms,
                coalesce(p.response_json, e.response_json)
         FROM blobs b LEFT JOIN deliveries d USING (blob_id)
         LEFT JOIN cache_pins p USING (blob_id) LEFT JOIN cache_entries e USING (blob_id)
         WHERE b.blob_id = ?1 AND b.state = 'ready' AND b.target_key = ?2 AND b.selector = ''",
    )?;

    let mut rows = statement.query(params![id.as_bytes().as_slice(), key.as_bytes()])?;
    let row = rows.next()?.ok_or_else(corrupt)?;
    let size = super::bytes(row, 0)?;

    let (etag, last_modified) = if let Some(digest) = row.get::<_, Option<[u8; 32]>>(1)? {
        (
            super::delivery_etag(&super::super::delivery::hex(&digest)),
            EpochMillis::new(row.get(2)?).map_err(|_| corrupt())?,
        )
    } else {
        let facts = Facts::cached(&row.get::<_, String>(3)?, None).ok_or_else(corrupt)?;

        if facts.content_length != size {
            return Err(corrupt());
        }

        (facts.etag, facts.last_modified)
    };

    Ok(ListedObject {
        key: key.to_owned(),
        etag,
        last_modified,
        size,
        storage_class: Some("STANDARD".to_owned()),
    })
}
