//! Filling a cover.
//!
//! A cover wants about four pieces of every age: four of about 18 hours, four
//! of 3 days, four of 12 days, and so on back to the first memory. Each age is
//! a bucket: "we aim for 4, but we compact when its twice our goal", "basically
//! a low and high watermark for each bucket". When a bucket would hold its
//! eighth piece, its oldest four fold into one piece of the next bucket and
//! four are left. Folding only keeps room: it widens the
//! time a piece stands for, and the memories that fit a piece are still chosen
//! by their own grain.
//!
//! Pieces complete one at a time by lived time, so how many a bucket holds
//! follows from the moment alone, with nothing remembered between calls. A
//! memory's length and the time it was written never move a piece.

use super::{Id, MOMENT_NS};

/// The low mark: how many pieces a bucket is left with, and how many pieces of
/// one bucket make a piece of the next.
const LOW: i128 = 4;

/// The high mark: a bucket folds when it would hold this many, so it holds
/// `LOW` to `HIGH - 1`.
const HIGH: i128 = 2 * LOW;

/// The width of the bottom bucket's pieces: 2^16 s, about 18.2 hours, on an
/// absolute clock (multiples since the TAI epoch).
pub const PIECE_NS: i128 = (1i128 << 16) * 1_000_000_000;

/// The share of the budget the buckets leave to the open piece, the one being
/// lived now. It also takes whatever room they don't use.
pub const OPEN_RESERVE: f64 = 0.04;

/// The lossy recollection selected for one reader, in time order: the oldest
/// bucket first, then the open piece.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecollectionCut {
    pub cover: Vec<usize>,
    pub used: usize,
    /// How many leading entries stand in finished pieces. They stay as they
    /// are until another piece finishes or a memory that starts in one of them
    /// arrives, so a consumer can keep them as one prefix.
    pub finished: usize,
    /// Bucket level (`0` = youngest finished bucket, larger = older/coarser
    /// bucket) of each leading finished entry, parallel to `cover[..finished]`.
    /// Non-increasing in emitted oldest-first order.
    pub finished_levels: Vec<u32>,
}

impl RecollectionCut {
    /// Strictly increasing leading entry counts closing each sealed bucket
    /// level boundary, oldest-first. Empty when `finished == 0`.
    pub fn sealed_boundaries(&self) -> Vec<usize> {
        let mut boundaries = Vec::new();
        let mut prev: Option<u32> = None;
        for (i, &level) in self.finished_levels.iter().enumerate() {
            if let Some(p) = prev {
                if level < p {
                    boundaries.push(i);
                }
            }
            prev = Some(level);
        }
        if !self.finished_levels.is_empty() {
            boundaries.push(self.finished_levels.len());
        }
        boundaries
    }
}

/// Where `bucket` ends, counted in bottom pieces, when piece `now` is open.
///
/// The bottom bucket ends where the open piece begins. A higher one ends one
/// of its pieces earlier than it could: that piece's worth still lies in the
/// bucket below, as its four smaller parts. So the bottom lists 4 to 7 pieces,
/// and every bucket above lists 3 to 6 and has one more still finer.
fn bucket_end(now: i128, bucket: u32) -> i128 {
    let width = LOW.pow(bucket);
    match bucket {
        0 => now,
        _ => (now.div_euclid(width) - 1) * width,
    }
}

/// The most pieces `bucket` lists: all but the fold's eighth, and above the
/// bottom all but the one still finer too.
fn most_listed(bucket: u32) -> usize {
    (if bucket == 0 { HIGH - 1 } else { HIGH - 2 }) as usize
}

/// Fill one piece `[start, end)` with the eligible memories that START in it,
/// `space` characters spread evenly over its lived time, and return what it
/// spent.
///
/// Each candidate's charged size turns the spot reached so far into one ideal
/// stretch of time, and the memory whose own start and end match it best is
/// taken. The time before the journal's first memory is not lived, so nothing
/// is spent on it. The first best memory that doesn't fit ends the piece.
#[allow(clippy::too_many_arguments)]
fn fill_piece(
    spans: &[(i128, i128, Id)],
    costs: &[usize],
    eligible: &[bool],
    earliest: i128,
    (start, end): (i128, i128),
    space: usize,
    cover: &mut Vec<usize>,
    preferred: Option<&[bool]>,
) -> usize {
    let lived = start.max(earliest);
    if space == 0 || lived >= end {
        return 0;
    }
    let time_at = |spot: usize| (end - lived) as f64 * spot.min(space) as f64 / space as f64;
    let mut candidates: Vec<usize> = (0..spans.len())
        .filter(|&i| eligible[i] && costs[i] > 0 && (start..end).contains(&spans[i].0))
        .collect();
    let first = cover.len();
    let mut used = 0usize;
    while used < space {
        let error = |&i: &usize| {
            let from = (spans[i].0 - lived) as f64;
            let width = spans[i].1.saturating_sub(spans[i].0).max(MOMENT_NS) as f64;
            let start_error = from - time_at(used);
            let end_error = from + width - time_at(used.saturating_add(costs[i]));
            start_error.mul_add(start_error, end_error * end_error)
        };
        let Some((at, &pick)) = candidates.iter().enumerate().min_by(|(_, a), (_, b)| {
            error(a)
                .total_cmp(&error(b))
                .then(spans[**a].2.cmp(&spans[**b].2))
        }) else {
            break;
        };
        if used.saturating_add(costs[pick]) > space {
            break;
        }
        used += costs[pick];
        cover.push(candidates.swap_remove(at));
    }
    if let Some(preferred) = preferred {
        candidates.retain(|&i| preferred[i]);
        for pick in cover[first..].iter_mut().filter(|i| !preferred[**i]) {
            // Substitute at most one leftover in this piece once all slots
            // have been filled. Both edges must be within an eighth of the
            // slot, and the replacement uses at most the original charge.
            let (from, to, _) = spans[*pick];
            let slop = time_at(costs[*pick]) / 8.0;
            if let Some((_, _, alternate)) = candidates
                .iter()
                .filter_map(|&i| {
                    let (alt_from, alt_to, id) = spans[i];
                    let start_error = alt_from.abs_diff(from) as f64;
                    let end_error = alt_to.abs_diff(to) as f64;
                    (costs[i] <= costs[*pick]
                        && alt_from < to
                        && from < alt_to
                        && start_error <= slop
                        && end_error <= slop)
                        .then_some((start_error * start_error + end_error * end_error, id, i))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
            {
                used -= costs[*pick] - costs[alternate];
                *pick = alternate;
                break;
            }
        }
    }
    used
}

/// Fill one reader's cover.
///
/// Every bucket has the same share of the budget: each fourfold step of age
/// weighs the same. Every piece of a bucket has the same size, the share over
/// the most pieces the bucket lists, whatever it lists now. What a piece
/// doesn't use goes to the next NEWER piece of its own bucket and no further,
/// so a piece that finishes changes none before it. The budget is thus the
/// high mark: a cover uses about three quarters of it on average, and the rest
/// is room for what is being lived.
///
/// The open piece is append-only: the eligible memories that start in it, in
/// time order. When its room is too small its OLDEST memories go first.
///
/// A memory written late about the past is a candidate for its piece at the
/// next render. Each exact-span structural class may appear once. Pure in the
/// spans, costs, eligibility and budget: no earlier cover, observation time or
/// clock.
pub fn select_recollection_cut(
    spans: &[(i128, i128, Id)],
    costs: &[usize],
    eligible: &[bool],
    budget: usize,
) -> RecollectionCut {
    select_recollection_cut_with_preference(spans, costs, eligible, budget, None, None)
}

pub(super) fn select_recollection_cut_with_preference(
    spans: &[(i128, i128, Id)],
    costs: &[usize],
    eligible: &[bool],
    budget: usize,
    preferred: Option<&[bool]>,
    neutral_min_level: Option<u32>,
) -> RecollectionCut {
    assert_eq!(spans.len(), costs.len());
    assert_eq!(spans.len(), eligible.len());
    let mut cut = RecollectionCut {
        cover: Vec::new(),
        used: 0,
        finished: 0,
        finished_levels: Vec::new(),
    };
    let (Some(earliest), Some(latest)) = (
        spans.iter().map(|span| span.0).min(),
        spans.iter().map(|span| span.1).max(),
    ) else {
        return cut;
    };
    let now = latest.div_euclid(PIECE_NS);
    let first = earliest.div_euclid(PIECE_NS);
    let mut buckets = 1u32;
    while bucket_end(now, buckets) > first {
        buckets += 1;
    }
    // When the journal reaches a new bucket the share, and so every piece's
    // size, changes once.
    let share = ((1.0 - OPEN_RESERVE) * budget as f64 / buckets as f64).floor() as usize;
    let mut finished_entries: Vec<(usize, u32)> = Vec::new();
    for bucket in (0..buckets).rev() {
        let width = LOW.pow(bucket);
        let size = share / most_listed(bucket);
        let bucket_preferred =
            preferred.filter(|_| neutral_min_level.is_none_or(|min| bucket < min));
        let mut spare = 0usize;
        let mut start = bucket_end(now, bucket + 1);
        while start < bucket_end(now, bucket) {
            let space = size + spare;
            let piece = (start * PIECE_NS, (start + width) * PIECE_NS);
            let before = cut.cover.len();
            let spent = fill_piece(
                spans,
                costs,
                eligible,
                earliest,
                piece,
                space,
                &mut cut.cover,
                bucket_preferred,
            );
            finished_entries.extend(cut.cover[before..].iter().map(|&idx| (idx, bucket)));
            spare = space - spent;
            cut.used += spent;
            start += width;
        }
    }
    cut.finished = finished_entries.len();
    // A piece holds the memories that start in it, and the pieces came oldest
    // first, so this sorts inside each piece: start, then end, then id.
    finished_entries.sort_by_key(|&(i, _)| spans[i]);
    cut.cover.clear();
    cut.cover.reserve(finished_entries.len());
    cut.finished_levels.reserve(finished_entries.len());
    for (idx, level) in finished_entries {
        cut.cover.push(idx);
        cut.finished_levels.push(level);
    }
    let mut open: Vec<usize> = (0..spans.len())
        .filter(|&i| eligible[i] && costs[i] > 0 && spans[i].0 >= now * PIECE_NS)
        .collect();
    open.sort_by_key(|&i| spans[i]);
    let mut kept: usize = open.iter().map(|&i| costs[i]).sum();
    let mut dropped = 0usize;
    while kept > budget - cut.used {
        kept -= costs[open[dropped]];
        dropped += 1;
    }
    cut.cover.extend_from_slice(&open[dropped..]);
    cut.used += kept;
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i128 = 3600 * 1_000_000_000;
    const DAY: i128 = 24 * H;
    /// Far from zero so the absolute clock is exercised, aligned to nothing.
    const BASE: i128 = 20_000 * DAY + 7 * H + 123_456_789;

    fn id(k: u128) -> Id {
        Id::new(u128::to_be_bytes(0x6A000000000000000000000000000000 + k)).expect("nonzero")
    }

    /// Hourly memories over `[0, hours)` plus one arc per day for the first
    /// `arc_days` days, with positional ids (a memory keeps its id when later
    /// ones are appended).
    fn journal(hours: i128, arc_days: i128) -> Vec<(i128, i128, Id)> {
        let mut spans: Vec<_> = (0..hours)
            .map(|h| (BASE + h * H, BASE + (h + 1) * H, id(h as u128 + 1)))
            .collect();
        for d in 0..arc_days {
            spans.push((
                BASE + d * DAY,
                BASE + (d + 1) * DAY,
                id(1_000_000 + d as u128),
            ));
        }
        spans
    }

    /// Costs that vary with the memory, so the fit test is exercised.
    fn costs(spans: &[(i128, i128, Id)]) -> Vec<usize> {
        spans
            .iter()
            .map(|span| 120 + ((span.0 - BASE).div_euclid(H) % 7) as usize * 40)
            .collect()
    }

    fn cut_at(spans: &[(i128, i128, Id)], budget: usize) -> RecollectionCut {
        select_recollection_cut(spans, &costs(spans), &vec![true; spans.len()], budget)
    }

    /// The ids a cut holds, in emitted order: all of them, or its finished part.
    fn ids(spans: &[(i128, i128, Id)], cut: &RecollectionCut) -> Vec<Id> {
        cut.cover.iter().map(|&i| spans[i].2).collect()
    }
    fn finished(spans: &[(i128, i128, Id)], cut: &RecollectionCut) -> Vec<Id> {
        ids(spans, cut)[..cut.finished].to_vec()
    }

    /// The open piece of a journal.
    fn open_piece(spans: &[(i128, i128, Id)]) -> i128 {
        spans
            .iter()
            .map(|s| s.1)
            .max()
            .unwrap()
            .div_euclid(PIECE_NS)
    }

    /// The pieces `bucket` lists when piece `now` is open, as ranges of bottom
    /// pieces, oldest first.
    fn listed(now: i128, bucket: u32) -> Vec<(i128, i128)> {
        let width = LOW.pow(bucket);
        let (from, to) = (bucket_end(now, bucket + 1), bucket_end(now, bucket));
        assert_eq!((to - from).rem_euclid(width), 0);
        (0..(to - from) / width)
            .map(|k| (from + k * width, from + (k + 1) * width))
            .collect()
    }

    /// The bottom bucket just before, at and just after a fold, and the bucket
    /// above it, which takes in the oldest four as one piece.
    #[test]
    fn a_bucket_folds_its_oldest_four_at_the_eighth() {
        let spans = |from: i128, n: i128, width: i128| -> Vec<(i128, i128)> {
            (0..n)
                .map(|k| (from + k * width, from + (k + 1) * width))
                .collect()
        };
        // Piece 1007 is open: the bottom lists its seven, 1000 to 1006.
        assert_eq!(listed(1007, 0), spans(1000, 7, 1));
        assert_eq!(listed(1007, 1), spans(976, 6, 4));
        // It finishes, and the bottom would hold eight. The oldest four, 1000
        // to 1003, are one 4-wide piece of the bucket above now.
        assert_eq!(listed(1008, 0), spans(1004, 4, 1));
        assert_eq!(listed(1008, 1), spans(976 + 16, 3, 4));
        // One later the bottom lists five again.
        assert_eq!(listed(1009, 0), spans(1004, 5, 1));
        assert_eq!(listed(1009, 1), spans(976 + 16, 3, 4));
        // At 1008 the bucket above would hold its eighth too: six listed, the
        // new one, and 1004 to 1007, which still lie in the bottom as their
        // four parts. So its oldest four, 976 to 991, fold in the same step.
        assert_eq!(*listed(1007, 2).last().unwrap(), (960, 976));
        assert_eq!(*listed(1008, 2).last().unwrap(), (976, 992));
    }

    /// Every bucket holds `LOW` to `HIGH - 1` pieces at every moment, counting
    /// above the bottom the one that still lies in the bucket below. The
    /// buckets meet without a gap, and no bucket lists more than it has room
    /// for.
    #[test]
    fn every_bucket_stays_between_its_marks() {
        let from = BASE.div_euclid(PIECE_NS);
        for now in from..from + 4096 {
            for bucket in 0..6u32 {
                let pieces = listed(now, bucket);
                let held = pieces.len() as i128 + i128::from(bucket > 0);
                assert!(
                    (LOW..HIGH).contains(&held),
                    "bucket {bucket} at {now}: {held}"
                );
                assert!(pieces.len() <= most_listed(bucket));
                assert_eq!(pieces[0].0, bucket_end(now, bucket + 1));
            }
        }
    }

    /// The days before now are never left to one wide piece: each of the last
    /// four finished pieces holds something, at every hour.
    #[test]
    fn the_newest_pieces_always_hold_something() {
        for hours in (40 * 24..70 * 24).step_by(5) {
            let spans = journal(hours, 35);
            let cut = cut_at(&spans, 60_000);
            assert!(cut.used <= 60_000);
            let now = open_piece(&spans);
            for piece in now - LOW..now {
                assert!(
                    cut.cover
                        .iter()
                        .any(|&i| spans[i].0.div_euclid(PIECE_NS) == piece),
                    "nothing from piece {} at hour {hours}",
                    piece - now
                );
            }
        }
    }

    /// A piece that finishes is appended. Every entry before it stays where it
    /// was, unless a bucket folds, and then every entry older than the folded
    /// pieces still does. Dividing a bucket's share over the pieces it holds
    /// fails this, and so does handing a leftover to an older piece.
    #[test]
    fn a_finished_piece_moves_no_older_entry() {
        let mut previous: Option<(i128, RecollectionCut, Vec<Id>, Vec<(i128, i128, Id)>)> = None;
        let (mut appended, mut folded) = (0, 0);
        for hours in 40 * 24..70 * 24 {
            let spans = journal(hours, 35);
            let cut = cut_at(&spans, 60_000);
            let (now, done) = (open_piece(&spans), finished(&spans, &cut));
            if let Some((was_now, _, was, was_spans)) = previous.take() {
                // Where the finest fold between the two moments reaches.
                let kept = if now == was_now {
                    now
                } else {
                    let widest = (1..6)
                        .filter(|&b| now.rem_euclid(LOW.pow(b)) == 0)
                        .max()
                        .unwrap_or(0);
                    bucket_end(was_now, widest + 1).min(bucket_end(now, widest + 1))
                };
                let older = |spans: &[(i128, i128, Id)], ids: &[Id]| -> usize {
                    ids.iter()
                        .take_while(|id| {
                            let span = spans.iter().find(|s| s.2 == **id).unwrap();
                            span.0.div_euclid(PIECE_NS) < kept
                        })
                        .count()
                };
                let stay = if now == was_now || now.rem_euclid(LOW) != 0 {
                    appended += usize::from(now != was_now);
                    was.len()
                } else {
                    let stay = older(&was_spans, &was);
                    folded += usize::from(stay > 0);
                    stay
                };
                assert!(
                    done.len() >= stay && done[..stay] == was[..stay],
                    "an older entry moved at hour {hours}"
                );
            }
            previous = Some((now, cut, done, spans));
        }
        assert!(appended > 20 && folded > 5, "{appended} {folded}");
    }

    /// A leftover goes to the next newer piece of its own bucket and no
    /// further: emptying a newer piece, or an older bucket, changes no older
    /// piece and no other bucket.
    #[test]
    fn a_leftover_goes_only_to_the_next_newer_piece() {
        let spans = journal(60 * 24, 0);
        let now = open_piece(&spans);
        let all = cut_at(&spans, 60_000);
        let without = |from: i128, to: i128| {
            let eligible: Vec<bool> = spans
                .iter()
                .map(|s| !(from..to).contains(&s.0.div_euclid(PIECE_NS)))
                .collect();
            let cut = select_recollection_cut(&spans, &costs(&spans), &eligible, 60_000);
            (cut, eligible)
        };
        let in_range = |cut: &RecollectionCut, from: i128, to: i128| -> Vec<Id> {
            cut.cover
                .iter()
                .filter(|&&i| (from..to).contains(&spans[i].0.div_euclid(PIECE_NS)))
                .map(|&i| spans[i].2)
                .collect()
        };
        let first = open_piece(&spans[..1]);
        // Emptying the newest piece of the bottom bucket changes nothing older.
        let (cut, _) = without(now - 1, now);
        assert_eq!(
            in_range(&cut, first, now - 1),
            in_range(&all, first, now - 1)
        );
        // Emptying the second bucket's oldest piece reaches its own newer
        // pieces only: the bottom bucket is as it was.
        let (from, to) = listed(now, 1)[0];
        let (cut, _) = without(from, to);
        assert_eq!(
            in_range(&cut, bucket_end(now, 1), now),
            in_range(&all, bucket_end(now, 1), now)
        );
        assert_ne!(
            in_range(&cut, to, bucket_end(now, 1)),
            in_range(&all, to, bucket_end(now, 1)),
            "the leftover is used"
        );
    }

    /// Nothing is spent on the time before the first memory: a piece that
    /// began long before it spreads its picks over the part that was lived.
    #[test]
    fn a_piece_spreads_over_its_lived_time_only() {
        let width = 64 * PIECE_NS;
        let begin = (BASE.div_euclid(4 * width) + 1) * 4 * width;
        let start = begin + 3 * width / 4;
        let hours = ((begin + 2 * width + 5 * H) - start) / H;
        let spans: Vec<_> = (0..hours)
            .map(|h| (start + h * H, start + (h + 1) * H, id(h as u128 + 1)))
            .collect();
        let cut = select_recollection_cut(
            &spans,
            &vec![150; spans.len()],
            &vec![true; spans.len()],
            80_000,
        );
        let end = begin + width;
        let picks: Vec<usize> = cut
            .cover
            .iter()
            .copied()
            .filter(|&i| spans[i].0 < end)
            .collect();
        assert!(picks.len() >= 8, "{} picks", picks.len());
        let early = picks
            .iter()
            .filter(|&&i| spans[i].0 - start < (end - start) / 2)
            .count() as f64
            / picks.len() as f64;
        assert!(early <= 0.6, "early fraction {early}");
    }

    /// The open piece holds exactly the memories that start in it, in time
    /// order, and grows at its end alone.
    #[test]
    fn the_open_piece_is_append_only() {
        let mut previous: Option<(i128, Vec<Id>)> = None;
        let mut grew = 0;
        for hours in 50 * 24..52 * 24 {
            let spans = journal(hours, 45);
            let cut = cut_at(&spans, 150_000);
            let now = open_piece(&spans);
            let open = &cut.cover[cut.finished..];
            assert!(open.iter().all(|&i| spans[i].0.div_euclid(PIECE_NS) == now));
            assert!(open.windows(2).all(|w| spans[w[0]].0 < spans[w[1]].0));
            let all = ids(&spans, &cut);
            if let Some((was_now, was)) = previous.take() {
                if was_now == now {
                    assert!(all.starts_with(&was), "cover rewritten at hour {hours}");
                    grew += 1;
                }
            }
            previous = Some((now, all));
        }
        assert!(grew > 10, "{grew}");
    }

    /// When its room is too small the open piece drops its OLDEST memories.
    #[test]
    fn the_open_piece_drops_its_oldest_first() {
        let start = (BASE.div_euclid(PIECE_NS) + 1) * PIECE_NS;
        let spans: Vec<_> = (0..20)
            .map(|k| {
                (
                    start + k * H / 2,
                    start + (k + 1) * H / 2,
                    id(k as u128 + 1),
                )
            })
            .collect();
        let costs = vec![100; spans.len()];
        let mut eligible = vec![true; spans.len()];
        let cut = select_recollection_cut(&spans, &costs, &eligible, 1_050);
        assert_eq!((cut.finished, cut.used), (0, 1_000));
        assert_eq!(cut.cover, (10..20).collect::<Vec<_>>());
        // An ineligible memory is never shown and frees its room.
        eligible[15] = false;
        let cut = select_recollection_cut(&spans, &costs, &eligible, 1_050);
        assert_eq!(cut.cover, [9, 10, 11, 12, 13, 14, 16, 17, 18, 19]);
    }

    /// The cover is read as a life is told: start, then end, then id, the
    /// finished pieces and the open one alike.
    #[test]
    fn the_cover_is_in_time_order() {
        let spans = journal(60 * 24 + 5, 60);
        let cut = cut_at(&spans, 60_000);
        assert!(cut.finished > 20 && cut.finished < cut.cover.len());
        assert!(cut.cover.windows(2).all(|w| spans[w[0]] < spans[w[1]]));
    }

    /// A journal may reach across the clock's origin (signed TAI before its
    /// epoch): the buckets end, and both sides are kept.
    #[test]
    fn a_journal_across_the_clock_origin_keeps_both_sides() {
        let spans = vec![(-PIECE_NS, 0, id(1)), (0, PIECE_NS, id(2))];
        let cut = select_recollection_cut(&spans, &[100, 100], &[true, true], 10_000);
        let mut picked = cut.cover.clone();
        picked.sort();
        assert_eq!(picked, [0, 1]);
        assert!(cut.used <= 10_000);
    }

    /// The order the candidates come in, and so the order memories were
    /// written in, changes nothing.
    #[test]
    fn the_cover_ignores_candidate_input_order() {
        let spans = journal(20 * 24, 18);
        let cut = cut_at(&spans, 20_000);
        assert!(cut.cover.len() < spans.len(), "a recollection is lossy");
        let mut reversed = spans.clone();
        reversed.reverse();
        assert_eq!(
            ids(&reversed, &cut_at(&reversed, 20_000)),
            ids(&spans, &cut)
        );
    }

    /// A candidate's charged length names one ideal stretch of time: it is
    /// taken over a shifted one of the same width and a narrow one of the same
    /// middle. The first best memory that doesn't fit ends its piece.
    #[test]
    fn a_candidates_length_names_its_ideal_stretch() {
        let piece = (0, 4 * PIECE_NS);
        let stretch = piece.1 / 10;
        let spans = vec![
            (0, stretch, id(3)),
            (stretch / 4, stretch + stretch / 4, id(1)),
            (stretch / 4, stretch * 3 / 4, id(2)),
        ];
        let fill = |space| {
            let mut cover = Vec::new();
            let used = fill_piece(
                &spans, &[10; 3], &[true; 3], 0, piece, space, &mut cover, None,
            );
            (cover, used)
        };
        assert_eq!(fill(100).0.first(), Some(&0));
        assert_eq!(fill(9), (vec![], 0));
        let cut = select_recollection_cut(&spans[..1], &[11], &[true], 10);
        assert_eq!((cut.cover.len(), cut.used), (0, 0));
    }

    #[test]
    fn a_cheaper_authored_overlap_leaves_room_for_open_memories() {
        let now = 7 * PIECE_NS;
        let spans = [
            (0, 3 * PIECE_NS / 4, id(1)),
            (PIECE_NS / 100, 76 * PIECE_NS / 100, id(2)),
            (now, now + PIECE_NS / 10, id(3)),
            (now + PIECE_NS / 10, now + PIECE_NS / 5, id(4)),
        ];
        let costs = [10, 6, 46, 45];
        let eligible = [true; 4];
        let plain = select_recollection_cut(&spans, &costs, &eligible, 100);
        assert_eq!(plain.cover, [0, 3]);
        assert_eq!(plain.used, 55);
        let tinted = select_recollection_cut_with_preference(
            &spans,
            &costs,
            &eligible,
            100,
            Some(&[false, true, false, false]),
            None,
        );
        assert_eq!(tinted.cover, [1, 2, 3]);
        assert_eq!(tinted.finished_levels, plain.finished_levels);
        assert_eq!(tinted.used, 97);
    }

    /// Every finished entry carries its exact bucket level, oldest-first and
    /// non-increasing, with `sealed_boundaries` marking each level transition.
    #[test]
    fn finished_levels_match_buckets_and_stay_non_increasing() {
        let spans = journal(220 * 24 + 5, 220);
        let cut = cut_at(&spans, 120_000);
        let now = open_piece(&spans);

        assert_eq!(cut.finished_levels.len(), cut.finished);
        assert!(cut.finished > 20 && cut.finished < cut.cover.len());
        assert!(
            cut.finished_levels.windows(2).all(|w| w[0] >= w[1]),
            "finished_levels must be non-increasing oldest-first: {:?}",
            cut.finished_levels
        );

        let mut distinct = Vec::new();
        for (&idx, &level) in cut.cover[..cut.finished]
            .iter()
            .zip(cut.finished_levels.iter())
        {
            let from = bucket_end(now, level + 1) * PIECE_NS;
            let to = bucket_end(now, level) * PIECE_NS;
            assert!(
                (from..to).contains(&spans[idx].0),
                "entry {idx} start {} not inside bucket {level} [{from}, {to})",
                spans[idx].0
            );
            if distinct.last().copied() != Some(level) {
                distinct.push(level);
            }
        }
        assert!(
            distinct.len() >= 3,
            "expected multi-bucket levels, got {distinct:?}"
        );
        assert_eq!(distinct.last().copied(), Some(0));

        let boundaries = cut.sealed_boundaries();
        assert_eq!(boundaries.len(), distinct.len());
        assert_eq!(boundaries.last().copied(), Some(cut.finished));
        assert!(boundaries.windows(2).all(|w| w[0] < w[1]));
        let mut start = 0usize;
        for (&end, &expected_level) in boundaries.iter().zip(distinct.iter()) {
            assert!(end > start);
            assert!(cut.finished_levels[start..end]
                .iter()
                .all(|&lvl| lvl == expected_level));
            start = end;
        }

        // Reversed input order keeps exact finished_levels.
        let mut reversed = spans.clone();
        reversed.reverse();
        let rev_cut = cut_at(&reversed, 120_000);
        assert_eq!(rev_cut.finished_levels, cut.finished_levels);
        assert_eq!(rev_cut.sealed_boundaries(), boundaries);
    }

    /// Single-bucket journals and empty/degenerate cases produce exact
    /// `finished_levels` and `sealed_boundaries`.
    #[test]
    fn finished_levels_cover_single_bucket_and_degenerate_cases() {
        // Empty journal.
        let empty = select_recollection_cut(&[], &[], &[], 10_000);
        assert_eq!(empty.finished, 0);
        assert!(empty.finished_levels.is_empty());
        assert!(empty.sealed_boundaries().is_empty());

        // Open-piece-only journal.
        let piece_start = (BASE.div_euclid(PIECE_NS) + 1) * PIECE_NS;
        let open_only: Vec<_> = (0..6)
            .map(|k| {
                (
                    piece_start + k * H,
                    piece_start + (k + 1) * H,
                    id(k as u128 + 1),
                )
            })
            .collect();
        let open_cut = select_recollection_cut(
            &open_only,
            &vec![100; open_only.len()],
            &vec![true; open_only.len()],
            10_000,
        );
        assert_eq!(open_cut.finished, 0);
        assert!(open_cut.finished_levels.is_empty());
        assert!(open_cut.sealed_boundaries().is_empty());
        assert_eq!(open_cut.cover.len(), open_only.len());

        // Single finished bucket (level 0 only): spans in pieces [now - 3, now) plus open piece now.
        let now_piece = BASE.div_euclid(PIECE_NS) + 10;
        let mut single_bucket = Vec::new();
        for offset in 1..=3i128 {
            let p_start = (now_piece - offset) * PIECE_NS;
            single_bucket.push((p_start + H, p_start + 2 * H, id(offset as u128)));
            single_bucket.push((p_start + 3 * H, p_start + 4 * H, id(10 + offset as u128)));
        }
        single_bucket.push((
            now_piece * PIECE_NS + H,
            now_piece * PIECE_NS + 2 * H,
            id(99),
        ));
        let single_costs = vec![100; single_bucket.len()];
        let single_elig = vec![true; single_bucket.len()];
        let single_cut =
            select_recollection_cut(&single_bucket, &single_costs, &single_elig, 20_000);
        assert_eq!(single_cut.finished, 6);
        assert_eq!(single_cut.finished_levels, vec![0; 6]);
        assert_eq!(single_cut.sealed_boundaries(), vec![6]);
        assert_eq!(single_cut.cover.len(), 7);

        // Zero budget and all-ineligible cases.
        let zero_budget = select_recollection_cut(&single_bucket, &single_costs, &single_elig, 0);
        assert_eq!(zero_budget.finished, 0);
        assert!(zero_budget.finished_levels.is_empty());
        assert!(zero_budget.sealed_boundaries().is_empty());

        let none_elig = select_recollection_cut(
            &single_bucket,
            &single_costs,
            &vec![false; single_bucket.len()],
            20_000,
        );
        assert_eq!(none_elig.finished, 0);
        assert!(none_elig.finished_levels.is_empty());
        assert!(none_elig.sealed_boundaries().is_empty());
    }

    /// `neutral_min_level = Some(1)` prevents cheaper-authored-overlap
    /// substitution inside `level >= 1` while still allowing it inside `level == 0`.
    #[test]
    fn neutral_min_level_prevents_older_bucket_overlap_substitution_while_keeping_level_0_personal()
    {
        // Anchor now = 200:
        // bucket_end(200, 1) = (200/4 - 1)*4 = 196 -> bucket 0 is [196..200) (4 pieces, size = share/7)
        // bucket_end(200, 2) = (200/16 - 1)*16 = 176 -> bucket 1 is [176..196) (5 pieces, size = share/6)
        // bucket 2 starts below 176 -> anchor at piece 160 so buckets == 3.
        // Putting candidates in the FIRST piece of bucket 1 ([176..180)) and bucket 0 ([196..197))
        // ensures spare == 0 so space == size exactly, and only one of the two overlapping
        // candidates fits per piece.
        let p = |piece: i128, off: i128| piece * PIECE_NS + off;
        let budget = 2_400; // share = 0.75 * 2400 / 3 = 600 -> bucket 1 size = 100, bucket 0 size = 85
        let b1_w = 4 * PIECE_NS;
        let b0_w = PIECE_NS;
        let spans = vec![
            // Anchor in bucket 2 so buckets == 3.
            (p(160, 0), p(160, 100), id(1)),
            // Bucket 1 first piece [176..180), space = 100:
            // idx 1 = exact-fit neutral (cost 90, width = 0.90 * b1_w)
            // idx 2 = slightly shifted preferred (cost 80, within 1/8 slop of idx 1)
            (p(176, 0), p(176, b1_w * 9 / 10), id(2)),
            (p(176, 1), p(176, b1_w * 9 / 10 - 1), id(3)),
            // Bucket 0 first piece [196..197), space = 85:
            // idx 3 = exact-fit neutral (cost 80, width = 80/85 * b0_w)
            // idx 4 = slightly shifted preferred (cost 75, within 1/8 slop of idx 3)
            (p(196, 0), p(196, b0_w * 80 / 85), id(4)),
            (p(196, 1), p(196, b0_w * 80 / 85 - 1), id(5)),
            // Open piece [200..201): sets now = 200.
            (p(200, 0), p(200, 100), id(6)),
        ];
        let costs = vec![50, 90, 80, 80, 75, 50];
        let eligible = vec![true; spans.len()];
        let pref = vec![false, false, true, false, true, false];

        let plain =
            select_recollection_cut_with_preference(&spans, &costs, &eligible, budget, None, None);
        let all_pref = select_recollection_cut_with_preference(
            &spans,
            &costs,
            &eligible,
            budget,
            Some(&pref),
            None,
        );
        let ge1_neutral = select_recollection_cut_with_preference(
            &spans,
            &costs,
            &eligible,
            budget,
            Some(&pref),
            Some(1),
        );
        let ge0_neutral = select_recollection_cut_with_preference(
            &spans,
            &costs,
            &eligible,
            budget,
            Some(&pref),
            Some(0),
        );

        // Plain picks neutral idx 1 in bucket 1 and idx 3 in bucket 0.
        assert!(plain.cover.contains(&1) && !plain.cover.contains(&2));
        assert!(plain.cover.contains(&3) && !plain.cover.contains(&4));

        // All-preferred substitutes BOTH bucket 1 (1 -> 2) and bucket 0 (3 -> 4).
        assert!(all_pref.cover.contains(&2) && !all_pref.cover.contains(&1));
        assert!(all_pref.cover.contains(&4) && !all_pref.cover.contains(&3));

        // neutral_min_level = Some(1): bucket 1 stays neutral (idx 1!), bucket 0 substitutes (idx 4!).
        assert!(
            ge1_neutral.cover.contains(&1) && !ge1_neutral.cover.contains(&2),
            "bucket 1 must stay neutral under Some(1): {:?}",
            ge1_neutral.cover
        );
        assert!(
            ge1_neutral.cover.contains(&4) && !ge1_neutral.cover.contains(&3),
            "bucket 0 must stay personal under Some(1): {:?}",
            ge1_neutral.cover
        );

        // neutral_min_level = Some(0): both bucket 1 and bucket 0 match plain exactly.
        assert_eq!(ge0_neutral.cover, plain.cover);
        assert_eq!(ge0_neutral.finished_levels, plain.finished_levels);
    }
}
