use std::ops::Range;

use gobby_core::ai::{EMBEDDINGS_MAX_BODY_BYTES, embedding_request_body_len};
use gobby_core::ai_context::AiContext;

use super::embedding::INDEXING_EMBED_QUERY_MODE;

pub(super) fn singleton_body_len(context: &AiContext, text: &String) -> usize {
    embedding_request_body_len(
        context,
        std::slice::from_ref(text),
        INDEXING_EMBED_QUERY_MODE,
    )
}

pub(super) fn batch_ranges(
    context: &AiContext,
    texts: &[String],
) -> Result<Vec<Range<usize>>, usize> {
    let envelope_bytes = embedding_request_body_len(context, &[], INDEXING_EMBED_QUERY_MODE);
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut bytes = envelope_bytes;
    for (index, text) in texts.iter().enumerate() {
        let singleton_bytes = singleton_body_len(context, text);
        if singleton_bytes > EMBEDDINGS_MAX_BODY_BYTES {
            return Err(singleton_bytes);
        }

        // Removing the empty envelope leaves the encoded JSON string. The only
        // extra byte when appending to a nonempty array is the comma.
        let added_bytes = singleton_bytes - envelope_bytes + usize::from(index > start);
        if bytes + added_bytes > EMBEDDINGS_MAX_BODY_BYTES {
            ranges.push(start..index);
            start = index;
            bytes = singleton_bytes;
        } else {
            bytes += added_bytes;
        }
    }
    if !texts.is_empty() {
        ranges.push(start..texts.len());
    }
    Ok(ranges)
}
