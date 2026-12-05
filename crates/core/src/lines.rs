use crate::repo::{Canary, Refusal};
use std::collections::HashMap;

pub const LINE_EDITS_MAX: usize = 1 << 12;

pub fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.split_inclusive(|byte| *byte == b'\n').collect()
}

pub fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

pub fn check_lines(count: usize, lines_max: u64) -> Result<(), Refusal> {
    if count as u64 > lines_max {
        return Err(Refusal::Full {
            bound: "merge_lines_max",
            value: count as u64,
        });
    }
    Ok(())
}

pub fn tokens<'a>(sides: &[&[&'a [u8]]]) -> Vec<Vec<u32>> {
    let mut ids: HashMap<&'a [u8], u32> = HashMap::new();
    sides
        .iter()
        .map(|side| {
            side.iter()
                .map(|line| {
                    let next = ids.len() as u32;
                    *ids.entry(line).or_insert(next)
                })
                .collect()
        })
        .collect()
}

pub fn matches(a: &[u32], b: &[u32]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let capacity = 2 * (a.len() + b.len()) + 2;
    let mut forward = vec![0isize; capacity];
    let mut backward = vec![0isize; capacity];
    match_range(a, b, 0, a.len(), 0, b.len(), &mut forward, &mut backward, &mut out);
    for pair in out.windows(2) {
        assert!(pair[0].0 < pair[1].0 && pair[0].1 < pair[1].1, "matches strictly increasing");
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn match_range(
    a: &[u32],
    b: &[u32],
    mut a_start: usize,
    mut a_end: usize,
    mut b_start: usize,
    mut b_end: usize,
    forward: &mut [isize],
    backward: &mut [isize],
    out: &mut Vec<(usize, usize)>,
) {
    while a_start < a_end && b_start < b_end && a[a_start] == b[b_start] {
        out.push((a_start, b_start));
        a_start += 1;
        b_start += 1;
    }
    let mut suffix = 0;
    while a_start < a_end && b_start < b_end && a[a_end - 1] == b[b_end - 1] {
        a_end -= 1;
        b_end -= 1;
        suffix += 1;
    }
    if a_start < a_end
        && b_start < b_end
        && let Some((x, y, u, v)) = middle_snake(&a[a_start..a_end], &b[b_start..b_end], forward, backward)
    {
        match_range(a, b, a_start, a_start + x, b_start, b_start + y, forward, backward, out);
        for offset in 0..(u - x) {
            out.push((a_start + x + offset, b_start + y + offset));
        }
        match_range(a, b, a_start + u, a_end, b_start + v, b_end, forward, backward, out);
    }
    for offset in 0..suffix {
        out.push((a_end + offset, b_end + offset));
    }
}

fn middle_snake(a: &[u32], b: &[u32], forward: &mut [isize], backward: &mut [isize]) -> Option<(usize, usize, usize, usize)> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let delta = n - m;
    let odd = delta & 1 == 1;
    let offset = (n + m + 1) as usize;
    let d_max = ((n + m + 1) / 2).min(LINE_EDITS_MAX as isize);
    forward[offset + 1] = 0;
    backward[offset + 1] = 0;
    for d in 0..=d_max {
        for k in (-d..=d).step_by(2) {
            let index = (offset as isize + k) as usize;
            let mut x = if k == -d || (k != d && forward[index - 1] < forward[index + 1]) {
                forward[index + 1]
            } else {
                forward[index - 1] + 1
            };
            let (x0, y0) = (x, x - k);
            let mut y = y0;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            forward[index] = x;
            let back = delta - k;
            if odd && back.abs() < d && x + backward[(offset as isize + back) as usize] >= n {
                return Some((x0 as usize, y0 as usize, x as usize, y as usize));
            }
        }
        for k in (-d..=d).step_by(2) {
            let index = (offset as isize + k) as usize;
            let mut x = if k == -d || (k != d && backward[index - 1] < backward[index + 1]) {
                backward[index + 1]
            } else {
                backward[index - 1] + 1
            };
            let (x0, y0) = (x, x - k);
            let mut y = y0;
            while x < n && y < m && a[(n - 1 - x) as usize] == b[(m - 1 - y) as usize] {
                x += 1;
                y += 1;
            }
            backward[index] = x;
            let front = delta - k;
            if !odd && front >= -d && front <= d && x + forward[(offset as isize + front) as usize] >= n {
                return Some(((n - x) as usize, (m - y) as usize, (n - x0) as usize, (m - y0) as usize));
            }
        }
    }
    None
}

pub enum Merged {
    Clean(Vec<u8>),
    Conflict,
}

pub fn merge3(base: &[u8], ours: &[u8], theirs: &[u8], lines_max: u64, canary: Canary) -> Result<Merged, Refusal> {
    let (base_lines, ours_lines, theirs_lines) = (lines(base), lines(ours), lines(theirs));
    check_lines(base_lines.len() + ours_lines.len() + theirs_lines.len(), lines_max)?;
    let ids = tokens(&[&base_lines, &ours_lines, &theirs_lines]);
    let to_ours = base_map(&ids[0], &ids[1]);
    let to_theirs = base_map(&ids[0], &ids[2]);
    let mut out: Vec<u8> = Vec::with_capacity(ours.len().max(theirs.len()));
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    loop {
        if i < ids[0].len() && to_ours[i] == Some(j) && to_theirs[i] == Some(k) {
            out.extend_from_slice(base_lines[i]);
            i += 1;
            j += 1;
            k += 1;
            continue;
        }
        let stable = (i..ids[0].len()).find_map(|index| match (to_ours[index], to_theirs[index]) {
            (Some(o), Some(t)) if o >= j && t >= k => Some((index, o, t)),
            _ => None,
        });
        let (next_i, next_j, next_k) = stable.unwrap_or((ids[0].len(), ids[1].len(), ids[2].len()));
        let chunk_base = &ids[0][i..next_i];
        let chunk_ours = &ids[1][j..next_j];
        let chunk_theirs = &ids[2][k..next_k];
        let take_theirs = chunk_ours == chunk_base && canary != Canary::RebaseDropsTheirs;
        let take = if take_theirs {
            &theirs_lines[k..next_k]
        } else if chunk_theirs == chunk_base || chunk_ours == chunk_theirs {
            &ours_lines[j..next_j]
        } else {
            return Ok(Merged::Conflict);
        };
        for line in take {
            out.extend_from_slice(line);
        }
        if stable.is_none() {
            return Ok(Merged::Clean(out));
        }
        (i, j, k) = (next_i, next_j, next_k);
    }
}

fn base_map(base: &[u32], side: &[u32]) -> Vec<Option<usize>> {
    let mut map = vec![None; base.len()];
    for (index, matched) in matches(base, side) {
        map[index] = Some(matched);
    }
    map
}
