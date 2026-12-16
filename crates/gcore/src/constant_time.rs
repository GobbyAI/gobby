/// Compares two byte strings in time that depends only on the longer length: every byte up to
/// that length is folded in, with the length difference, and nothing returns early.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len = a.len().max(b.len());
    let mut difference = a.len() ^ b.len();
    for index in 0..len {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        difference |= usize::from(left ^ right);
    }
    std::hint::black_box(difference) == 0
}
