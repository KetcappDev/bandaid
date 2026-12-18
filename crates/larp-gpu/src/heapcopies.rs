//! `LARP_HEAP_COPY_COMPACT=1` (off by default): a batch of the fed heap's copies, all into one card
//! buffer, cut to the last writer of each byte ([`plan`]). The chunks that are left are disjoint, so
//! they go in one list, and bytes a later copy of the batch writes again are not copied. Every byte ends
//! as the batch's last writer left it, as with the runs (`host::copy_runs_one`); the test
//! `every_byte_comes_from_the_last_writer` checks that exhaustively over small batches.

use std::collections::BinaryHeap;

/// A disjoint part of a queued upload, with `skip` bytes taken off its front.
pub(crate) struct Chunk {
    pub(crate) copy: usize,
    pub(crate) skip: u64,
    pub(crate) len: u64,
}

/// For one destination buffer, keep the last queued writer of each byte.
/// Sweep by destination offset, with the most recent live writer on top.
pub(crate) fn plan(count: usize, range: impl Fn(usize) -> (u64, u64)) -> Option<Vec<Chunk>> {
    if count == 0 {
        return Some(Vec::new());
    }
    let first = range(0);
    let last = count - 1;
    if first == range(last) && (1..last).all(|copy| range(copy) == first) {
        let (start, len) = first;
        if len == 0 {
            return None;
        }
        start.checked_add(len)?;
        return Some(vec![Chunk {
            copy: last,
            skip: 0,
            len,
        }]);
    }

    let mut uploads = Vec::with_capacity(count);
    for copy in 0..count {
        let (start, len) = range(copy);
        if len == 0 {
            return None;
        }
        uploads.push((start, copy, start.checked_add(len)?));
    }
    uploads.sort_unstable_by_key(|&(start, _, _)| start);
    let mut uploads = uploads.into_iter().peekable();
    let mut active = BinaryHeap::new();
    let mut chunks: Vec<Chunk> = Vec::with_capacity(count);
    let mut at = 0;

    loop {
        while uploads.peek().is_some_and(|&(start, _, _)| start <= at) {
            let (start, copy, end) = uploads.next().unwrap();
            active.push((copy, start, end));
        }
        while active.peek().is_some_and(|&(_, _, end)| end <= at) {
            active.pop();
        }
        let Some(&(copy, start, end)) = active.peek() else {
            let Some(&(next, _, _)) = uploads.peek() else {
                break;
            };
            at = next;
            continue;
        };
        let until = uploads.peek().map_or(end, |&(next, _, _)| end.min(next));
        let skip = at - start;
        let len = until - at;
        if let Some(last) = chunks.last_mut()
            && last.copy == copy
            && last.skip + last.len == skip
        {
            last.len += len;
        } else {
            chunks.push(Chunk { copy, skip, len });
        }
        at = until;
    }
    Some(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(uploads: &[(u64, u64)]) {
        let mut expected = [None; 32];
        for (copy, &(start, len)) in uploads.iter().enumerate() {
            for skip in 0..len {
                expected[(start + skip) as usize] = Some((copy, skip));
            }
        }

        let mut actual = [None; 32];
        let mut end = 0;
        for chunk in plan(uploads.len(), |copy| uploads[copy]).unwrap() {
            let (start, len) = uploads[chunk.copy];
            let at = start + chunk.skip;
            assert!(at >= end && chunk.len > 0 && chunk.skip + chunk.len <= len);
            end = at + chunk.len;
            for i in 0..chunk.len {
                actual[(at + i) as usize] = Some((chunk.copy, chunk.skip + i));
            }
        }
        assert_eq!(actual, expected, "{uploads:?}");
    }

    #[test]
    fn every_byte_comes_from_the_last_writer() {
        check(&[]);
        let ranges: Vec<_> = (0..6)
            .flat_map(|start| (1..=6 - start).map(move |len| (start, len)))
            .collect();
        for &a in &ranges {
            for &b in &ranges {
                for &c in &ranges {
                    check(&[a, b, c, (12, 5), (10, 2)]);
                }
            }
        }
    }

    #[test]
    fn fully_shadowed_uploads_do_not_split_the_winner() {
        let uploads = [(3, 2), (8, 2), (0, 32)];
        let chunks = plan(uploads.len(), |copy| uploads[copy]).unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!((chunks[0].copy, chunks[0].skip, chunks[0].len), (2, 0, 32));
    }

    #[test]
    fn identical_uploads_keep_only_the_last_copy() {
        let chunks = plan(512, |_| (12, 16)).unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            (chunks[0].copy, chunks[0].skip, chunks[0].len),
            (511, 0, 16)
        );
    }

    #[test]
    fn invalid_ranges_use_the_original_planner() {
        assert!(plan(1, |_| (8, 0)).is_none());
        assert!(plan(1, |_| (u64::MAX, 1)).is_none());
    }
}
