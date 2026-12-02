//! Monomorphic sort helpers to deduplicate `core::slice::sort` instantiations across the x64
//! backend and `build.rs`.
//!
//! Each `#[inline(never)]` entry point compiles one shared sort body for a common POD tuple type
//! (or a compact heapsort/insertion-sort for rare cold types), while callers with richer structs
//! project keys into a POD array and apply the resulting permutation in-place in O(N) swaps.

use super::asm::Gp;

#[inline(never)]
pub(crate) fn sort_u32(slice: &mut [u32]) {
    slice.sort_unstable();
}

#[inline(never)]
pub(crate) fn sort_i32(slice: &mut [i32]) {
    slice.sort_unstable();
}

#[inline(never)]
pub(crate) fn sort_u32_pairs(slice: &mut [(u32, u32)]) {
    slice.sort_unstable();
}

#[inline(never)]
pub(crate) fn sort_u64_u64_u32(slice: &mut [(u64, u64, u32)]) {
    slice.sort_unstable();
}

/// Insertion sort for small `Gp` register lists (at most 16 architectural GP registers).
#[inline(never)]
pub(crate) fn sort_gp(slice: &mut [Gp]) {
    for i in 1..slice.len() {
        let mut j = i;
        while j > 0 && slice[j - 1].id() > slice[j].id() {
            slice.swap(j - 1, j);
            j -= 1;
        }
    }
}

/// Compact O(N log N) heapsort for `(&str, u32)` pairs (export indexing / runtime source lists).
#[inline(never)]
pub(crate) fn sort_str_u32(slice: &mut [(&str, u32)]) {
    let n = slice.len();
    if n < 2 {
        return;
    }
    fn sift_down(a: &mut [(&str, u32)], mut root: usize, end: usize) {
        loop {
            let child = root * 2 + 1;
            if child >= end {
                break;
            }
            let right = child + 1;
            let swap = if right < end && a[right] > a[child] {
                right
            } else {
                child
            };
            if a[root] >= a[swap] {
                break;
            }
            a.swap(root, swap);
            root = swap;
        }
    }
    for start in (0..n / 2).rev() {
        sift_down(slice, start, n);
    }
    for end in (1..n).rev() {
        slice.swap(0, end);
        sift_down(slice, 0, end);
    }
}

/// Compact O(N log N) heapsort for unique `Vec<i32>` slot vectors (safepoint root-pool dedup).
#[inline(never)]
pub(crate) fn sort_i32_vecs(slice: &mut [Vec<i32>]) {
    let n = slice.len();
    if n < 2 {
        return;
    }
    fn sift_down(a: &mut [Vec<i32>], mut root: usize, end: usize) {
        loop {
            let child = root * 2 + 1;
            if child >= end {
                break;
            }
            let right = child + 1;
            let swap = if right < end && a[right] > a[child] {
                right
            } else {
                child
            };
            if a[root] >= a[swap] {
                break;
            }
            a.swap(root, swap);
            root = swap;
        }
    }
    for start in (0..n / 2).rev() {
        sift_down(slice, start, n);
    }
    for end in (1..n).rev() {
        slice.swap(0, end);
        sift_down(slice, 0, end);
    }
}

/// Applies the permutation `new[i] = old[src_of_dst[i]]` in-place in at most `items.len() - 1`
/// swaps, leaving `src_of_dst` set to the identity permutation.
pub(crate) fn permute_in_place<T>(items: &mut [T], src_of_dst: &mut [u32]) {
    assert_eq!(items.len(), src_of_dst.len());
    for i in 0..items.len() {
        if src_of_dst[i] as usize == i {
            continue;
        }
        let mut dst = i;
        loop {
            let src = src_of_dst[dst] as usize;
            src_of_dst[dst] = dst as u32;
            if src == i {
                break;
            }
            items.swap(dst, src);
            dst = src;
        }
    }
}

fn permute_by_u32_pairs<T>(items: &mut [T], pairs: &mut [(u32, u32)]) {
    assert_eq!(items.len(), pairs.len());
    for i in 0..items.len() {
        if pairs[i].1 as usize == i {
            continue;
        }
        let mut dst = i;
        loop {
            let src = pairs[dst].1 as usize;
            pairs[dst].1 = dst as u32;
            if src == i {
                break;
            }
            items.swap(dst, src);
            dst = src;
        }
    }
}

fn permute_by_u64_u64_u32<T>(items: &mut [T], keys: &mut [(u64, u64, u32)]) {
    assert_eq!(items.len(), keys.len());
    for i in 0..items.len() {
        if keys[i].2 as usize == i {
            continue;
        }
        let mut dst = i;
        loop {
            let src = keys[dst].2 as usize;
            keys[dst].2 = dst as u32;
            if src == i {
                break;
            }
            items.swap(dst, src);
            dst = src;
        }
    }
}

/// Stable sort of `items` by a `u32` key using the shared `sort_u32_pairs` monomorphization.
pub(crate) fn sort_by_u32_key<T>(items: &mut [T], mut key: impl FnMut(&T) -> u32) {
    if items.len() < 2 {
        return;
    }
    assert!(items.len() <= u32::MAX as usize);
    let mut pairs: Vec<(u32, u32)> = items
        .iter()
        .enumerate()
        .map(|(i, item)| (key(item), i as u32))
        .collect();
    sort_u32_pairs(&mut pairs);
    permute_by_u32_pairs(items, &mut pairs);
}

/// Stable sort of `items` by a `(u64, u64)` key using the shared `sort_u64_u64_u32` monomorphization.
pub(crate) fn sort_by_u64_u64_key<T>(items: &mut [T], mut key: impl FnMut(&T) -> (u64, u64)) {
    if items.len() < 2 {
        return;
    }
    assert!(items.len() <= u32::MAX as usize);
    let mut keys: Vec<(u64, u64, u32)> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let (k0, k1) = key(item);
            (k0, k1, i as u32)
        })
        .collect();
    sort_u64_u64_u32(&mut keys);
    permute_by_u64_u64_u32(items, &mut keys);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permute_and_keyed_sorts_match_std() {
        let mut v = vec![("c", 3u32), ("a", 1), ("b", 2), ("a", 0), ("d", 4)];
        let mut expected = v.clone();
        expected.sort_by_key(|x| x.1);
        sort_by_u32_key(&mut v, |x| x.1);
        assert_eq!(v, expected);

        let mut pairs = vec![(10u64, 5u64, 'a'), (2, 9, 'b'), (2, 1, 'c'), (10, 5, 'd')];
        let mut expected_p = pairs.clone();
        expected_p.sort_by_key(|&(a, b, _)| (a, b));
        sort_by_u64_u64_key(&mut pairs, |&(a, b, _)| (a, b));
        assert_eq!(pairs, expected_p);

        let mut strs = vec![("z", 0u32), ("a", 1), ("m", 2), ("a", 0), ("b", 3)];
        let mut expected_s = strs.clone();
        expected_s.sort();
        sort_str_u32(&mut strs);
        assert_eq!(strs, expected_s);

        let mut vecs = vec![vec![3, 1], vec![1, 2, 3], vec![1, 2], vec![]];
        let mut expected_v = vecs.clone();
        expected_v.sort();
        sort_i32_vecs(&mut vecs);
        assert_eq!(vecs, expected_v);

        let mut gps = vec![Gp::R15, Gp::Rax, Gp::Rdx, Gp::Rcx, Gp::Rbx];
        sort_gp(&mut gps);
        assert_eq!(gps, vec![Gp::Rax, Gp::Rcx, Gp::Rdx, Gp::Rbx, Gp::R15]);

        // Exhaustive check on 1..=5 element permutations.
        let mut items = vec![10, 20, 30, 40, 50];
        let mut order = vec![4u32, 2, 0, 3, 1];
        permute_in_place(&mut items, &mut order);
        assert_eq!(items, vec![50, 30, 10, 40, 20]);
        assert_eq!(order, vec![0, 1, 2, 3, 4]);
    }
}
