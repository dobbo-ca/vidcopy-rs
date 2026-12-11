//! Frame-rate class, target rate and kept frames. `docs/rate.md` is the specification; the
//! section names below refer to it.
//!
//! The streaming core is O(1) in memory: [`presentation`] sorts decode-order timestamps with a
//! window of 16, [`Classifier`] is the first walk (class), and [`Keeper`] the second (keep or
//! drop per frame, `short_gap`, `g_min`, `s_max`). [`plan`] runs both walks over a collected list
//! and returns the kept flags; it is O(N) and exists for tests and tools.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};

use crate::arith::{abs, add, floor_div, mul, sub};
use crate::{Error, Unsupported};

const TIMING: Error = Error::Unsupported(Unsupported::Timing("timing"));

/// The standard rates `sn/sd`, in this order (Standard rates).
pub const STANDARD: [(u32, u32); 16] = [
    (24000, 1001),
    (24, 1),
    (25, 1),
    (30000, 1001),
    (30, 1),
    (48000, 1001),
    (48, 1),
    (50, 1),
    (60000, 1001),
    (60, 1),
    (100, 1),
    (120000, 1001),
    (120, 1),
    (200, 1),
    (240000, 1001),
    (240, 1),
];

/// The target rates: the standard rates at or below 30.
const T30: [(u32, u32); 5] = [(24000, 1001), (24, 1), (25, 1), (30000, 1001), (30, 1)];

/// The deepest reorder accepted; the sorting heap holds one more.
const DEPTH: usize = 16;

/// `s_max` saturates here; every level rejects it.
const S_MAX_CAP: usize = 301;

/// The class of a source's frame rate (Classifier).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateClass {
    /// The at-most-30 test passes.
    AtMost30,
    /// The constant-frame-rate test passes with the nominal rate `sn/sd`.
    Cfr { sn: u32, sd: u32 },
    /// Neither test passes.
    VfrAbove30,
}

/// The whole plan for one video track, from [`plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub class: RateClass,
    /// The target rate `(tn, td)` when the copy is decimated; `None` when it is not.
    pub target: Option<(u32, u32)>,
    /// Keep (`true`) or drop, per frame in presentation order. O(N): tests and tools only.
    pub kept: Vec<bool>,
    /// Frames dropped because they were closer than 1/60 s to the last kept frame.
    pub short_gap: u64,
    /// The smallest gap between consecutive kept frames, in ticks; `None` below 2 kept frames.
    pub g_min: Option<u64>,
    /// The most kept frames in any window `(p - ts, p]` ending on a kept frame, at most 301.
    pub s_max: u32,
}

/// Classifies, picks the target and keeps frames for one video track. `pts` is in decode order,
/// in ticks of the `mdhd` timescale `ts`. `full_frame_rate` is the full-frame-rate opt-in: every
/// frame is kept and the class only feeds the level choice.
///
/// Errors: `ts = 0` is `Timing`, checked first; then a `pts` outside `i64` or a reorder deeper
/// than 16 is `Timing`; no samples is `VideoTrackCount`.
pub fn plan(
    pts: impl IntoIterator<Item = i128>,
    ts: u32,
    full_frame_rate: bool,
) -> Result<Plan, Error> {
    let mut classifier = Classifier::new(ts)?;
    let sorted = presentation(pts).collect::<Result<Vec<i64>, Error>>()?;
    for &p in &sorted {
        classifier.push(p)?;
    }
    let class = classifier.finish()?;
    let target = target(class, full_frame_rate);
    let mut keeper = Keeper::new(ts, target, full_frame_rate)?;
    let mut kept = Vec::with_capacity(sorted.len());
    for &p in &sorted {
        kept.extend(keeper.push(p)?);
    }
    kept.extend(keeper.finish()?);
    Ok(Plan {
        class,
        target,
        kept,
        short_gap: keeper.short_gap(),
        g_min: keeper.g_min(),
        s_max: keeper.s_max(),
    })
}

/// The target rate (Target rate): `None` with the opt-in or at or below 30; the divisor rule for a
/// `Cfr` rate above 30; 30/1 for `VfrAbove30`.
pub fn target(class: RateClass, full_frame_rate: bool) -> Option<(u32, u32)> {
    if full_frame_rate {
        return None;
    }
    match class {
        RateClass::AtMost30 => None,
        RateClass::VfrAbove30 => Some((30, 1)),
        RateClass::Cfr { sn, sd } if u64::from(sn) > u64::from(sd).saturating_mul(30) => {
            let (sn, sd) = (u64::from(sn), u64::from(sd));
            let found = (2..=10u64).find_map(|d| {
                T30.iter().copied().find(|&(tn, td)| {
                    sn.checked_mul(u64::from(td))
                        == u64::from(tn).checked_mul(sd).and_then(|v| v.checked_mul(d))
                })
            });
            // Every standard rate above 30 finds its divisor by 8; 30 is the stated fallback.
            Some(found.unwrap_or((30, 1)))
        }
        RateClass::Cfr { .. } => None,
    }
}

/// Decode-order timestamps to presentation order, from [`presentation`]. Yields `Timing` (and
/// then nothing) for a `pts` outside `i64` or a reorder deeper than 16.
#[derive(Debug)]
pub struct Presentation<I> {
    pts: I,
    heap: BinaryHeap<Reverse<(i64, u64)>>,
    pushed: u64,
    last: Option<i64>,
    failed: bool,
}

/// Sorts `pts` (decode order) by value, equal values in decode order, with a min-heap of at most
/// 17 entries (Presentation order).
pub fn presentation<I: IntoIterator<Item = i128>>(pts: I) -> Presentation<I::IntoIter> {
    Presentation {
        pts: pts.into_iter(),
        heap: BinaryHeap::with_capacity(DEPTH.saturating_add(1)),
        pushed: 0,
        last: None,
        failed: false,
    }
}

impl<I> Presentation<I> {
    fn push(&mut self, p: i128) -> Result<(), Error> {
        let p = i64::try_from(p).map_err(|_| TIMING)?;
        if self.last.is_some_and(|l| p < l) {
            return Err(TIMING);
        }
        self.heap.push(Reverse((p, self.pushed)));
        self.pushed = self.pushed.checked_add(1).ok_or(TIMING)?;
        Ok(())
    }
}

impl<I: Iterator<Item = i128>> Iterator for Presentation<I> {
    type Item = Result<i64, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        while self.heap.len() <= DEPTH {
            let Some(p) = self.pts.next() else { break };
            if let Err(e) = self.push(p) {
                self.failed = true;
                return Some(Err(e));
            }
        }
        let Reverse((p, _)) = self.heap.pop()?;
        self.last = Some(p);
        Some(Ok(p))
    }
}

/// The first walk: the at-most-30 test and the per-gap CFR test, streamed. Push every `pts` in
/// presentation order, then [`finish`](Self::finish).
#[derive(Debug, Clone)]
pub struct Classifier {
    ts: i128,
    n: u64,
    first: i128,
    last: i128,
    g_max: i128,
    at_most_30: bool,
    gap_ok: [bool; 16],
}

impl Classifier {
    /// `ts = 0` is `Timing`.
    pub fn new(ts: u32) -> Result<Self, Error> {
        if ts == 0 {
            return Err(TIMING);
        }
        Ok(Self {
            ts: i128::from(ts),
            n: 0,
            first: 0,
            last: 0,
            g_max: 0,
            at_most_30: true,
            gap_ok: [true; 16],
        })
    }

    /// The next `pts` in presentation order; a decrease is `Timing`.
    pub fn push(&mut self, p: i64) -> Result<(), Error> {
        let p = i128::from(p);
        let ts = self.ts;
        if self.n == 0 {
            self.first = p;
        } else {
            let g = sub(p, self.last)?;
            if g < 0 {
                return Err(TIMING);
            }
            for (ok, &(sn, sd)) in self.gap_ok.iter_mut().zip(&STANDARD) {
                if *ok {
                    *ok = gap_passes(g, ts, i128::from(sn), i128::from(sd))?;
                }
            }
        }
        // G(i) = 6003 p[i] - 200 i ts; the test fails when max(G(0..=i)) - G(i) > 200 ts.
        let g_i = sub(mul(6003, p)?, mul(mul(200, i128::from(self.n))?, ts)?)?;
        if self.n == 0 || g_i > self.g_max {
            self.g_max = g_i;
        }
        if sub(self.g_max, g_i)? > mul(200, ts)? {
            self.at_most_30 = false;
        }
        self.last = p;
        self.n = self.n.checked_add(1).ok_or(TIMING)?;
        Ok(())
    }

    /// The class (Class and decision order). No samples is `VideoTrackCount`.
    pub fn finish(&self) -> Result<RateClass, Error> {
        if self.n == 0 {
            return Err(Error::Unsupported(Unsupported::VideoTrackCount));
        }
        if self.at_most_30 {
            return Ok(RateClass::AtMost30);
        }
        let a = mul(i128::from(self.n.saturating_sub(1)), self.ts)?;
        let span = sub(self.last, self.first)?;
        if self.n < 2 || span == 0 {
            return Ok(RateClass::VfrAbove30);
        }
        // The nominal rate: the in-window rate nearest the mean, an exact tie to the /1001 rate.
        let mut best: Option<(i128, i128, i128, bool)> = None;
        for (&(sn, sd), &ok) in STANDARD.iter().zip(&self.gap_ok) {
            let (sn, sd) = (i128::from(sn), i128::from(sd));
            let dist = abs(sub(mul(a, sd)?, mul(sn, span)?)?)?;
            if mul(2000, dist)? > mul(sn, span)? {
                continue;
            }
            let nearer = match best {
                None => true,
                Some((bsn, _, bdist, _)) => {
                    let (lhs, rhs) = (mul(dist, bsn)?, mul(bdist, sn)?);
                    lhs < rhs || (lhs == rhs && sd == 1001)
                }
            };
            if nearer {
                best = Some((sn, sd, dist, ok));
            }
        }
        match best {
            Some((sn, sd, _, true)) => Ok(RateClass::Cfr {
                sn: u32::try_from(sn).map_err(|_| TIMING)?,
                sd: u32::try_from(sd).map_err(|_| TIMING)?,
            }),
            _ => Ok(RateClass::VfrAbove30),
        }
    }
}

/// The per-gap test: `g` is within half a nominal frame of `k >= 1` nominal frames, strictly.
fn gap_passes(g: i128, ts: i128, sn: i128, sd: i128) -> Result<bool, Error> {
    let tsd = mul(ts, sd)?;
    let two_sn_g = mul(mul(2, sn)?, g)?;
    let k = floor_div(add(two_sn_g, tsd)?, mul(2, tsd)?)?;
    Ok(k >= 1 && abs(sub(two_sn_g, mul(mul(2, k)?, tsd)?)?)? < tsd)
}

/// The second walk: keep or drop each frame (Slot rule; Minimum gap). Push every `pts` in
/// presentation order; each push returns the decision for the frame before it (a key needs the
/// next frame), and [`finish`](Self::finish) returns the last frame's.
#[derive(Debug, Clone)]
pub struct Keeper {
    ts: i128,
    full_frame_rate: bool,
    target: Option<(i128, i128)>,
    p0: i128,
    before: Option<i128>,
    pending: Option<i128>,
    index: i128,
    next_slot: i128,
    last_kept: Option<i128>,
    short_gap: u64,
    g_min: Option<u64>,
    window: VecDeque<i128>,
    s_max: u32,
}

impl Keeper {
    /// `target` from [`target`]: `Some` decimates to it, `None` keeps the source timing (with the
    /// short-gap rule). `full_frame_rate` keeps every frame. `ts = 0` is `Timing`.
    pub fn new(ts: u32, target: Option<(u32, u32)>, full_frame_rate: bool) -> Result<Self, Error> {
        if ts == 0 {
            return Err(TIMING);
        }
        Ok(Self {
            ts: i128::from(ts),
            full_frame_rate,
            target: target.map(|(tn, td)| (i128::from(tn), i128::from(td))),
            p0: 0,
            before: None,
            pending: None,
            index: 0,
            next_slot: 0,
            last_kept: None,
            short_gap: 0,
            g_min: None,
            window: VecDeque::with_capacity(S_MAX_CAP.saturating_add(1)),
            s_max: 0,
        })
    }

    /// The next `pts` in presentation order; returns the previous frame's decision. A decrease
    /// is `Timing`.
    pub fn push(&mut self, p: i64) -> Result<Option<bool>, Error> {
        let p = i128::from(p);
        let out = match self.pending {
            Some(f) => {
                if p < f {
                    return Err(TIMING);
                }
                let keep = self.decide(f, Some(p))?;
                self.index = add(self.index, 1)?;
                Some(keep)
            }
            None => {
                self.p0 = p;
                None
            }
        };
        self.before = self.pending;
        self.pending = Some(p);
        Ok(out)
    }

    /// The last frame's decision; `None` when nothing was pushed.
    pub fn finish(&mut self) -> Result<Option<bool>, Error> {
        match self.pending.take() {
            Some(f) => self.decide(f, None).map(Some),
            None => Ok(None),
        }
    }

    pub fn short_gap(&self) -> u64 {
        self.short_gap
    }

    pub fn g_min(&self) -> Option<u64> {
        self.g_min
    }

    pub fn s_max(&self) -> u32 {
        self.s_max
    }

    /// The loop of Minimum gap for frame `f` (its `pts`), `next` the following frame's `pts`.
    fn decide(&mut self, f: i128, next: Option<i128>) -> Result<bool, Error> {
        if !self.full_frame_rate {
            let slot = match self.target {
                None => self.index,
                Some((tn, td)) => {
                    let key = match (next, self.before) {
                        (Some(n), _) => add(f, n)?,
                        (None, Some(b)) => sub(mul(3, f)?, b)?,
                        (None, None) => mul(2, f)?,
                    };
                    let num = mul(sub(key, mul(2, self.p0)?)?, tn)?;
                    floor_div(num, mul(mul(2, self.ts)?, td)?)?
                }
            };
            if slot < self.next_slot {
                return Ok(false);
            }
            if let Some(l) = self.last_kept
                && mul(60, sub(f, l)?)? < self.ts
            {
                self.short_gap = self.short_gap.checked_add(1).ok_or(TIMING)?;
                return Ok(false);
            }
            self.next_slot = add(slot, 1)?;
        }
        self.keep(f)?;
        Ok(true)
    }

    fn keep(&mut self, f: i128) -> Result<(), Error> {
        if let Some(l) = self.last_kept {
            let g = u64::try_from(sub(f, l)?).map_err(|_| TIMING)?;
            self.g_min = Some(self.g_min.map_or(g, |m| m.min(g)));
        }
        self.last_kept = Some(f);
        let start = sub(f, self.ts)?;
        while self.window.front().is_some_and(|&q| q <= start) {
            self.window.pop_front();
        }
        self.window.push_back(f);
        if self.window.len() > S_MAX_CAP {
            self.window.pop_front();
        }
        let len = u32::try_from(self.window.len()).unwrap_or(u32::MAX);
        self.s_max = self.s_max.max(len);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(ts: u32, p: &[i128]) -> Result<Plan, Error> {
        plan(p.iter().copied(), ts, false)
    }

    fn kept_pts(p: &[i128], plan: &Plan) -> Vec<i128> {
        p.iter()
            .zip(&plan.kept)
            .filter(|&(_, &k)| k)
            .map(|(&q, _)| q)
            .collect()
    }

    fn from_gaps(gaps: &[i128]) -> Vec<i128> {
        let mut p = vec![0];
        let mut at = 0;
        for &g in gaps {
            at += g;
            p.push(at);
        }
        p
    }

    /// `10j` for `j in 0..=last` except `skip`.
    fn grid10(last: i128, skip: &[i128]) -> Vec<i128> {
        (0..=last)
            .filter(|j| !skip.contains(j))
            .map(|j| 10 * j)
            .collect()
    }

    const CFR_5994: RateClass = RateClass::Cfr {
        sn: 60000,
        sd: 1001,
    };
    const CFR_60: RateClass = RateClass::Cfr { sn: 60, sd: 1 };
    const T_2997: Option<(u32, u32)> = Some((30000, 1001));
    const T_30: Option<(u32, u32)> = Some((30, 1));

    /// One row of the golden table with every kept `pts` listed.
    #[allow(clippy::too_many_arguments)]
    fn row(
        ts: u32,
        p: &[i128],
        class: RateClass,
        target: Option<(u32, u32)>,
        kept: &[i128],
        short_gap: u64,
        g_min: Option<u64>,
    ) {
        let got = run(ts, p).unwrap();
        assert_eq!(got.class, class);
        assert_eq!(got.target, target);
        assert_eq!(kept_pts(p, &got), kept);
        assert_eq!(got.short_gap, short_gap);
        assert_eq!(got.g_min, g_min);
    }

    /// One row given by count and last kept `pts`.
    #[allow(clippy::too_many_arguments)]
    fn row_count(
        ts: u32,
        p: &[i128],
        class: RateClass,
        target: Option<(u32, u32)>,
        count: usize,
        last: i128,
        short_gap: u64,
        g_min: Option<u64>,
    ) {
        let got = run(ts, p).unwrap();
        assert_eq!(got.class, class);
        assert_eq!(got.target, target);
        let k = kept_pts(p, &got);
        assert_eq!(k.len(), count);
        assert_eq!(k.last(), Some(&last));
        assert_eq!(got.short_gap, short_gap);
        assert_eq!(got.g_min, g_min);
    }

    #[test]
    fn e1_e3_touching_windows() {
        let p = [0, 1500, 3001, 4502, 6003];
        row(90000, &p, CFR_5994, T_2997, &[0, 3001, 6003], 0, Some(3001));
        let p = [0, 1500, 3000, 4501, 6002];
        row(90000, &p, CFR_60, T_30, &[0, 3000, 6002], 0, Some(3000));
        let p = [0, 1500, 3001, 4502, 6004];
        row(90000, &p, CFR_5994, T_2997, &[0, 3001, 6004], 0, Some(3001));
    }

    #[test]
    fn e4_e5_drops() {
        let p = grid10(2000, &[1000]);
        assert_eq!(p.len(), 2000);
        row_count(600, &p, CFR_5994, T_2997, 1000, 20000, 0, Some(20));
        // The same frames at target 30 keep 1001.
        let mut k = Keeper::new(600, T_30, false).unwrap();
        let mut n = 0;
        for &q in &p {
            n += usize::from(k.push(q as i64).unwrap() == Some(true));
        }
        n += usize::from(k.finish().unwrap() == Some(true));
        assert_eq!(n, 1001);

        let p = grid10(2002, &[500, 1000, 1500]);
        assert_eq!(p.len(), 2000);
        row_count(600, &p, CFR_5994, T_2997, 1001, 20020, 0, Some(20));
        let p = grid10(2002, &[400, 800, 1200, 1600]);
        assert_eq!(p.len(), 1999);
        let v = RateClass::VfrAbove30;
        row_count(600, &p, v, T_30, 1002, 20020, 0, Some(10));
    }

    #[test]
    fn e6_clock_fast() {
        let gaps: Vec<i128> = (1..=6003)
            .map(|i: u32| if i.is_multiple_of(200) { 9 } else { 10 })
            .collect();
        let p = from_gaps(&gaps);
        assert_eq!((p.len(), p.last()), (6004, Some(&60000)));
        row_count(600, &p, CFR_60, T_30, 3001, 60000, 0, Some(19));
        let mut gaps = gaps;
        if let Some(g) = gaps.last_mut() {
            *g = 9;
        }
        let p = from_gaps(&gaps);
        let v = RateClass::VfrAbove30;
        row_count(600, &p, v, T_30, 3001, 59999, 0, Some(19));
    }

    #[test]
    fn e7_e8_bursts() {
        let p = [0, 54, 200, 254, 400, 454, 600];
        row(6000, &p, CFR_60, T_30, &[0, 200, 400, 600], 0, Some(200));

        let mut gaps = vec![51, 51, 200, 51, 200, 200, 51, 51, 51, 51, 51];
        for _ in 0..46 {
            gaps.extend([51, 51, 200]);
        }
        let p = from_gaps(&gaps);
        assert_eq!((p.len(), p.last()), (150, Some(&14900)));
        let mut idx = vec![
            0, 2, 4, 5, 7, 11, 13, 16, 17, 19, 22, 23, 25, 28, 29, 31, 34, 35, 37,
        ];
        idx.extend((39..=115).step_by(2));
        idx.extend([
            116, 119, 121, 122, 125, 127, 128, 131, 133, 134, 137, 139, 140, 143, 145, 146, 148,
            149,
        ]);
        assert_eq!(idx.len(), 76);
        let kept: Vec<i128> = idx.iter().map(|&i| p[i]).collect();
        row(6000, &p, CFR_60, T_30, &kept, 0, Some(102));
    }

    #[test]
    fn e9_e11_cfr30_bursts() {
        let a = RateClass::AtMost30;
        let p = [0, 101, 400, 501, 800, 901, 1200];
        row(6000, &p, a, None, &p, 0, Some(101));
        let p = [0, 99, 400, 499, 800, 899, 1200];
        row(6000, &p, a, None, &[0, 400, 800, 1200], 3, Some(400));
        let p: Vec<i128> = (0..=60)
            .map(|j| {
                if j <= 30 {
                    101 * j
                } else {
                    3030 + 299 * (j - 30)
                }
            })
            .collect();
        assert_eq!(p.last(), Some(&12000));
        row(
            6000,
            &p,
            RateClass::Cfr { sn: 30, sd: 1 },
            None,
            &p,
            0,
            Some(101),
        );
    }

    #[test]
    fn e12_5994_at_600() {
        let p: Vec<i128> = (0..=2000).map(|j| 10 * j + j / 100).collect();
        assert_eq!(p.last(), Some(&20020));
        let even: Vec<i128> = p.iter().step_by(2).copied().collect();
        assert_eq!(even.len(), 1001);
        row(600, &p, CFR_5994, T_2997, &even, 0, Some(20));
    }

    #[test]
    fn e13_e16_vfr_and_edges() {
        let v = RateClass::VfrAbove30;
        let p = [0, 10, 30, 40, 60, 70, 90, 100, 120];
        row(
            600,
            &p,
            v,
            T_30,
            &[0, 10, 40, 60, 70, 100, 120],
            0,
            Some(10),
        );
        let p = [0, 10, 30, 40, 60, 70, 90];
        row(600, &p, v, T_30, &[0, 10, 40, 60, 70, 90], 0, Some(10));
        let a = RateClass::AtMost30;
        row(600, &[0], a, None, &[0], 0, None);
        row(600, &[0, 1], a, None, &[0], 1, None);
        assert_eq!(run(0, &[0, 1, 2]), Err(TIMING));
    }

    #[test]
    fn target_table() {
        let rows = [
            (48000, 1001, 2, (24000, 1001)),
            (48, 1, 2, (24, 1)),
            (50, 1, 2, (25, 1)),
            (60000, 1001, 2, (30000, 1001)),
            (60, 1, 2, (30, 1)),
            (100, 1, 4, (25, 1)),
            (120000, 1001, 4, (30000, 1001)),
            (120, 1, 4, (30, 1)),
            (200, 1, 8, (25, 1)),
            (240000, 1001, 8, (30000, 1001)),
            (240, 1, 8, (30, 1)),
        ];
        for (sn, sd, d, t) in rows {
            let class = RateClass::Cfr { sn, sd };
            assert_eq!(target(class, false), Some(t));
            assert_eq!(target(class, true), None);
            // An exact grid keeps every d-th frame (but the last, which depends on its key).
            let (ts, n) = (90000i128, 64i128);
            let (sn, sd) = (i128::from(sn), i128::from(sd));
            let p: Vec<i128> = (0..n).map(|j| j * ts * sd / sn).collect();
            let got = run(90000, &p).unwrap();
            assert_eq!(got.class, class);
            for (j, &k) in got.kept.iter().enumerate().take(p.len() - 1) {
                assert_eq!(k, j.is_multiple_of(d), "{class:?} frame {j}");
            }
        }
        for (sn, sd) in T30 {
            assert_eq!(target(RateClass::Cfr { sn, sd }, false), None);
        }
        assert_eq!(target(RateClass::VfrAbove30, false), T_30);
        assert_eq!(target(RateClass::AtMost30, false), None);
    }

    #[test]
    fn small_clips_and_the_kept_count_bound() {
        // 3 frames at 50 fps are AtMost30 and all kept.
        row(
            600,
            &[0, 12, 24],
            RateClass::AtMost30,
            None,
            &[0, 12, 24],
            0,
            Some(12),
        );
        // 5 frames at 100 fps floored at ts 9973 are VfrAbove30 and keep j = 0 and 3.
        let p: Vec<i128> = (0..5).map(|j| j * 9973 / 100).collect();
        row(
            9973,
            &p,
            RateClass::VfrAbove30,
            T_30,
            &[0, 299],
            0,
            Some(299),
        );
        // A 60 fps grid with the last frame one tick early keeps the 1001 even frames.
        let mut p = grid10(2000, &[]);
        if let Some(q) = p.last_mut() {
            *q = 19999;
        }
        let even: Vec<i128> = p.iter().step_by(2).copied().collect();
        row(600, &p, CFR_60, T_30, &even, 0, Some(19));
        // 60 fps, 5 frames: 3 kept.
        row(
            600,
            &grid10(4, &[]),
            CFR_60,
            T_30,
            &[0, 20, 40],
            0,
            Some(20),
        );
    }

    #[test]
    fn minimum_gap_examples() {
        // The minimum gap is a condition on the candidate: frame 9 yields to frame 31.
        let mut k = Keeper::new(600, T_30, false).unwrap();
        let mut kept = vec![];
        for p in [0, 9, 31, 45] {
            kept.extend(k.push(p).unwrap());
        }
        kept.extend(k.finish().unwrap());
        assert_eq!(kept, [true, false, true, true]);
        assert_eq!((k.short_gap(), k.g_min()), (1, Some(14)));
        // At the source timing, a run of short gaps drops every frame within 1/60 s.
        let mut k = Keeper::new(600, None, false).unwrap();
        let mut kept = vec![];
        for p in [0, 4, 8, 12, 30] {
            kept.extend(k.push(p).unwrap());
        }
        kept.extend(k.finish().unwrap());
        assert_eq!(kept, [true, false, false, true, true]);
        assert_eq!(k.short_gap(), 2);
    }

    #[test]
    fn s_max_cap() {
        let p: Vec<i128> = (0..=301).collect();
        let got = plan(p.iter().copied(), 600, true).unwrap();
        assert_eq!((got.s_max, got.g_min), (301, Some(1)));
        assert!(got.kept.iter().all(|&k| k));
        let got = run(600, &p).unwrap();
        assert!(got.s_max <= 60);
    }

    #[test]
    fn per_gap_half_frame_edges() {
        // 60 fps at ts 600: exactly half and one and a half frames fail, one tick inside passes.
        for (g, pass) in [
            (4, false),
            (5, false),
            (6, true),
            (14, true),
            (15, false),
            (16, true),
        ] {
            assert_eq!(gap_passes(g, 600, 60, 1), Ok(pass), "g = {g}");
        }
    }

    /// `l + 1` frames spanning exactly `last` ticks, gaps within one tick of `last / l`.
    fn span(l: i128, last: i128) -> Vec<i128> {
        (0..=l).map(|j| j * last / l).collect()
    }

    #[test]
    fn window_edges_and_tie_points() {
        let v = RateClass::VfrAbove30;
        for m in [48u32, 60, 120, 240] {
            let ts = 100 * m;
            let at = RateClass::Cfr { sn: m, sd: 1 };
            let at_1001 = RateClass::Cfr {
                sn: 1000 * m,
                sd: 1001,
            };
            // Upper edge of the `m` window (mean 2001m/2000), then one tick outside.
            assert_eq!(run(ts, &span(2001, 200_000)).unwrap().class, at);
            assert_eq!(run(ts, &span(2001, 199_999)).unwrap().class, v);
            // Lower edge of the `/1001` window, then one tick outside.
            assert_eq!(run(ts, &span(1999, 200_200)).unwrap().class, at_1001);
            assert_eq!(run(ts, &span(1999, 200_201)).unwrap().class, v);
            // The tie point 2000m/2001 goes to `/1001`; one tick shorter puts `/1001` outside its window.
            assert_eq!(run(ts, &span(2000, 200_100)).unwrap().class, at_1001);
            assert_eq!(run(ts, &span(2000, 200_099)).unwrap().class, at);
        }
    }

    #[test]
    fn clock_drift() {
        // Rate times `k / 10000` for drift -6..=6 per 10000: `ts = m*k` over gaps of 10000
        // (an `m` grid) and 10010 (a `1000m/1001` grid). +-5 sit exactly on window edges.
        let v = RateClass::VfrAbove30;
        for m in [48u32, 60, 120, 240] {
            let at = RateClass::Cfr { sn: m, sd: 1 };
            let at_1001 = RateClass::Cfr {
                sn: 1000 * m,
                sd: 1001,
            };
            for (k, grid_m, grid_1001) in [
                (9994, at_1001, v),
                (9995, at_1001, at_1001),
                (9996, at, at_1001),
                (10004, at, at_1001),
                (10005, at, at),
                (10006, v, at),
            ] {
                let p: Vec<i128> = (0..=10).map(|j| 10000 * j).collect();
                assert_eq!(run(m * k, &p).unwrap().class, grid_m, "m {m}, k {k}");
                let p: Vec<i128> = (0..=10).map(|j| 10010 * j).collect();
                assert_eq!(run(m * k, &p).unwrap().class, grid_1001, "m {m}, k {k}");
            }
        }
    }

    #[test]
    fn errors() {
        let vtc = Error::Unsupported(Unsupported::VideoTrackCount);
        assert_eq!(run(600, &[]), Err(vtc));
        assert_eq!(plan([0i128; 0], 600, true), Err(vtc));
        // ts = 0 comes first, even where the at-most-30 test would pass.
        for n in [0, 1, 2, 5] {
            let p: Vec<i128> = (0..n).map(|j| 1000 * j).collect();
            assert_eq!(run(0, &p), Err(TIMING));
            assert_eq!(plan(p.iter().copied(), 0, true), Err(TIMING));
        }
        let max = i128::from(i64::MAX);
        let min = i128::from(i64::MIN);
        assert_eq!(run(600, &[0, max + 1]), Err(TIMING));
        assert_eq!(run(600, &[min - 1]), Err(TIMING));
        // Within i64 at both ends: every product still fits i128.
        let got = run(u32::MAX, &[min, 0, max]).unwrap();
        assert_eq!(got.kept, [true, true, true]);
        let got = run(600, &[max - 20, max - 10, max]).unwrap();
        assert_eq!(got.kept.len(), 3);
    }

    /// B-pyramid decode order over frames `0..=2^levels`: reorder count `levels`.
    fn pyramid(levels: u32) -> Vec<i128> {
        fn rec(lo: i128, hi: i128, out: &mut Vec<i128>) {
            if hi - lo < 2 {
                return;
            }
            let m = (lo + hi) / 2;
            out.push(m);
            rec(lo, m, out);
            rec(m, hi, out);
        }
        let top = 1i128 << levels;
        let mut out = vec![0, top];
        rec(0, top, &mut out);
        out.iter().map(|&j| 10 * j).collect()
    }

    #[test]
    fn reorder_window() {
        for levels in 1..=16 {
            let d = pyramid(levels);
            let mut sorted = d.clone();
            sorted.sort_unstable();
            let got: Vec<i64> = presentation(d.iter().copied())
                .map(Result::unwrap)
                .collect();
            assert!(
                got.iter()
                    .map(|&q| i128::from(q))
                    .eq(sorted.iter().copied())
            );
            assert_eq!(run(600, &d), run(600, &sorted), "levels {levels}");
        }
        assert_eq!(run(600, &pyramid(17)), Err(TIMING));
        // One frame decoded k frames late: reorder count k.
        for (k, ok) in [(16, true), (17, false)] {
            let mut d: Vec<i128> = vec![0];
            d.extend((2..=k + 1).map(|j| 10 * j));
            d.push(10);
            d.extend((k + 2..k + 40).map(|j| 10 * j));
            assert_eq!(run(600, &d).is_ok(), ok, "late by {k}");
        }
        // Equal pts keep decode order and are not a reorder.
        assert!(run(600, &[0, 10, 10, 10, 20]).is_ok());
    }

    // ---- Properties over generated cases (a fixed-seed xorshift64, no generator crate). ----

    struct Xorshift(u64);

    impl Xorshift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: u64) -> i128 {
            i128::from(self.next() % n)
        }

        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[(self.next() % items.len() as u64) as usize]
        }
    }

    const TIMESCALES: [u32; 9] = [600, 1000, 6000, 24000, 30000, 60000, 90000, 9973, u32::MAX];

    /// `(ts, pts)` in presentation order.
    fn generate(rng: &mut Xorshift) -> (u32, Vec<i128>) {
        let ts = rng.pick(&TIMESCALES);
        let t = i128::from(ts);
        let n = rng.pick(&[1usize, 2, 3, 4, 5, 64, 300]);
        let (sn, sd) = rng.pick(&STANDARD);
        let (sn, sd) = (i128::from(sn), i128::from(sd));
        let grid = |j: i128| j * t * sd / sn;
        let half = rng.below(2);
        let mut p: Vec<i128> = match rng.below(6) {
            // CFR, floored or rounded half up.
            0 => (0..n as i128)
                .map(|j| (2 * j * t * sd + half * sn) / (2 * sn))
                .collect(),
            // Jitter below half a nominal frame.
            1 => {
                let a = (t * sd / (2 * sn) - 1).max(0);
                (0..n as i128)
                    .map(|j| grid(j) + rng.below(2 * a as u64 + 1) - a)
                    .collect()
            }
            // Drops.
            2 => (0..4 * n as i128)
                .filter(|_| rng.below(8) != 0)
                .map(grid)
                .collect(),
            // VFR: gaps of 1/120, 1/60, 1/30 and 1/24 s.
            3 => {
                let mut at = 0;
                (0..n)
                    .map(|_| {
                        let q = at;
                        at += t / rng.pick(&[120, 60, 30, 24]);
                        q
                    })
                    .collect()
            }
            // Bursts: two random gaps.
            4 => {
                let (g1, g2) = (rng.below(ts as u64 / 20 + 1), rng.below(ts as u64 / 10 + 1));
                let mut at = 0;
                (0..n)
                    .map(|_| {
                        let q = at;
                        at += if rng.below(2) == 0 { g1 } else { g2 };
                        q
                    })
                    .collect()
            }
            // Short gaps, duplicates included.
            _ => {
                let mut at = 0;
                (0..n)
                    .map(|_| {
                        let q = at;
                        at += rng.below(ts as u64 / 40 + 1);
                        q
                    })
                    .collect()
            }
        };
        if p.is_empty() {
            p.push(0);
        }
        p.sort_unstable();
        let shift = rng.below(2001) - 1000;
        let (lo, hi) = (i128::from(i64::MIN), i128::from(i64::MAX));
        let fits = |q: i128| q >= lo && q <= hi;
        if p.iter().all(|&q| fits(q + shift * t)) {
            for q in &mut p {
                *q += shift * t;
            }
        }
        (ts, p)
    }

    /// The at-most-30 test by its pairwise definition.
    fn at_most_30_pairwise(p: &[i128], ts: i128) -> bool {
        p.iter().enumerate().all(|(i, &a)| {
            p.iter()
                .enumerate()
                .skip(i + 1)
                .all(|(j, &b)| 6003 * (b - a) >= 200 * ts * (j as i128 - i as i128 - 1))
        })
    }

    /// The class by the definitions, two passes: the mean window and tie first, then every gap
    /// against the nominal rate only.
    fn class_two_pass(p: &[i128], ts: i128) -> RateClass {
        if at_most_30_pairwise(p, ts) {
            return RateClass::AtMost30;
        }
        let a = (p.len() as i128 - 1) * ts;
        let span = p[p.len() - 1] - p[0];
        if p.len() < 2 || span == 0 {
            return RateClass::VfrAbove30;
        }
        let in_window: Vec<(i128, i128, i128)> = STANDARD
            .iter()
            .map(|&(sn, sd)| (i128::from(sn), i128::from(sd)))
            .map(|(sn, sd)| (sn, sd, (a * sd - sn * span).abs()))
            .filter(|&(sn, _, d)| 2000 * d <= sn * span)
            .collect();
        let Some(&first) = in_window.first() else {
            return RateClass::VfrAbove30;
        };
        let (sn, sd, _) = in_window.iter().skip(1).fold(first, |b, &c| {
            let (l, r) = (c.2 * b.0, b.2 * c.0);
            if l < r || (l == r && c.1 == 1001) {
                c
            } else {
                b
            }
        });
        let ok = p.windows(2).all(|w| {
            let g = w[1] - w[0];
            let k = (2 * sn * g + ts * sd).div_euclid(2 * ts * sd);
            k >= 1 && (2 * sn * g - 2 * k * ts * sd).abs() < ts * sd
        });
        if ok {
            RateClass::Cfr {
                sn: sn as u32,
                sd: sd as u32,
            }
        } else {
            RateClass::VfrAbove30
        }
    }

    /// The source-timing loop with `s(f) = f`.
    fn source_timing(p: &[i128], ts: i128) -> Vec<bool> {
        let mut last: Option<i128> = None;
        p.iter()
            .map(|&q| {
                let keep = last.is_none_or(|l| 60 * (q - l) >= ts);
                if keep {
                    last = Some(q);
                }
                keep
            })
            .collect()
    }

    fn key(p: &[i128], f: usize) -> i128 {
        match (p.get(f + 1), f.checked_sub(1).and_then(|b| p.get(b))) {
            (Some(&n), _) => p[f] + n,
            (None, Some(&b)) => 3 * p[f] - b,
            (None, None) => 2 * p[f],
        }
    }

    #[test]
    fn properties() {
        for seed in 1..=600u64 {
            let mut rng = Xorshift(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let (ts, p) = generate(&mut rng);
            let t = i128::from(ts);
            let got = run(ts, &p).unwrap();
            let all = plan(p.iter().copied(), ts, true).unwrap();
            let ctx = format!("seed {seed} ts {ts} n {}", p.len());

            // Streaming equals the two-pass definitions; the at-most-30 test decides first.
            assert_eq!(got.class, class_two_pass(&p, t), "{ctx}");
            assert_eq!(all.class, got.class, "{ctx}");

            // Opt-in keeps all.
            assert!(all.kept.iter().all(|&k| k), "{ctx}");
            assert_eq!((all.short_gap, all.target), (0, None), "{ctx}");

            // First frame; minimum gap; g_min; s_max.
            assert_eq!(got.kept.len(), p.len(), "{ctx}");
            assert!(got.kept[0], "{ctx}");
            let k = kept_pts(&p, &got);
            assert!(k.windows(2).all(|w| 60 * (w[1] - w[0]) >= t), "{ctx}");
            let g_min = k.windows(2).map(|w| (w[1] - w[0]) as u64).min();
            assert_eq!(got.g_min, g_min, "{ctx}");
            let s_max = k
                .iter()
                .map(|&e| k.iter().filter(|&&q| q > e - t && q <= e).count())
                .max()
                .unwrap_or(0)
                .min(301);
            assert_eq!(got.s_max as usize, s_max, "{ctx}");
            assert!(got.s_max <= 60, "{ctx}");

            // At or below 30 is never decimated.
            if got.target.is_none() {
                assert_eq!(got.kept, source_timing(&p, t), "{ctx}");
            }

            // Kept-count bound: kept frames have strictly increasing slots.
            if let Some((tn, td)) = got.target {
                let (tn, td) = (i128::from(tn), i128::from(td));
                let kept_idx: Vec<usize> = (0..p.len()).filter(|&f| got.kept[f]).collect();
                for (m, &f) in kept_idx.iter().enumerate() {
                    assert!(
                        2 * m as i128 * t * td <= (key(&p, f) - 2 * p[0]) * tn,
                        "{ctx}"
                    );
                }
                let (mm, q) = (kept_idx.len() as i128, k[k.len() - 1]);
                let qi = kept_idx[kept_idx.len() - 1];
                let g = if qi + 1 < p.len() {
                    p[qi + 1] - q
                } else if qi > 0 {
                    q - p[qi - 1]
                } else {
                    0
                };
                assert!(2 * (mm - 1) * t * td <= (2 * (q - p[0]) + g) * tn, "{ctx}");
                if mm >= 2 {
                    assert!((mm - 2) * t * td <= (q - p[0]) * tn, "{ctx}");
                }
            }

            // Invariance under a shift and under scaling by 7.
            let shifted: Vec<i128> = p.iter().map(|&q| q - 12345).collect();
            if shifted.iter().all(|&q| i64::try_from(q).is_ok()) {
                assert_eq!(run(ts, &shifted).unwrap(), got, "{ctx}");
            }
            let scaled: Vec<i128> = p.iter().map(|&q| 7 * q).collect();
            if let Some(ts7) = ts.checked_mul(7)
                && scaled.iter().all(|&q| i64::try_from(q).is_ok())
            {
                let s = run(ts7, &scaled).unwrap();
                assert_eq!(
                    (s.class, s.target, &s.kept),
                    (got.class, got.target, &got.kept)
                );
                assert_eq!(s.g_min, got.g_min.map(|g| 7 * g), "{ctx}");
            }

            // Any decode order within the window gives the same plan: reversed blocks of up
            // to 17 frames.
            let mut decode = Vec::with_capacity(p.len());
            let mut rest = &p[..];
            while !rest.is_empty() {
                let b = (rng.below(17) as usize + 1).min(rest.len());
                decode.extend(rest[..b].iter().rev());
                rest = &rest[b..];
            }
            assert_eq!(run(ts, &decode).unwrap(), got, "{ctx}");
        }
    }

    #[test]
    fn exact_grids_keep_every_dth() {
        // Every standard rate above 30 at every timescale, floored and rounded: the kept frames
        // among j < N-1 are those with j mod d = 0 whenever the class is the grid rate.
        for ts in TIMESCALES {
            for (sn, sd) in STANDARD {
                let Some((tn, td)) = target(RateClass::Cfr { sn, sd }, false) else {
                    continue;
                };
                let d = (u64::from(sn) * u64::from(td) / (u64::from(tn) * u64::from(sd))) as usize;
                let (t, sn, sd) = (i128::from(ts), i128::from(sn), i128::from(sd));
                for half in [0, 1] {
                    let p: Vec<i128> = (0..2001)
                        .map(|j| (2 * j * t * sd + half * sn) / (2 * sn))
                        .collect();
                    let got = run(ts, &p).unwrap();
                    if got.class
                        != (RateClass::Cfr {
                            sn: sn as u32,
                            sd: sd as u32,
                        })
                    {
                        continue;
                    }
                    for (j, &k) in got.kept.iter().enumerate().take(p.len() - 1) {
                        assert_eq!(k, j.is_multiple_of(d), "ts {ts} {sn}/{sd} j {j}");
                    }
                }
            }
        }
    }
}
