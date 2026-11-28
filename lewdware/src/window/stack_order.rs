//! The engine's model of how its popups are stacked, and the one restack that keeps the screen
//! in line with it.
//!
//! Each shown popup has a `z_index`. Higher numbers are drawn above lower ones. Windows with the
//! same number keep the order they were raised in: the most recently shown (or clicked) is on top,
//! which is how popups stacked before `z_index` existed. Every change to the model needs at most one
//! call to the platform (see `stacking.rs`), because the windows beside it are already in place.
//!
//! Pure and generic over the key, so it can be tested without windows and the stacking probe can
//! include it directly.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::Hash;

/// What the platform has to do to one window to match the model after a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restack<K> {
    /// Put it on top of every other popup.
    Raise,
    /// Put it directly below this one.
    Below(K),
    /// Put it directly above this one. Only X11 asks for this ([`StackOrder::reconcile`] and
    /// [`StackOrder::placement`]).
    Above(K),
    /// It is already where it should be.
    Nothing,
}

#[derive(Debug)]
pub struct StackOrder<K> {
    /// Bottom to top, so `z_index` never decreases along it.
    entries: Vec<(K, i32)>,
    /// Each entry's `z_index`, to find it without a scan.
    z_indexes: HashMap<K, i32>,
}

impl<K> Default for StackOrder<K> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            z_indexes: HashMap::new(),
        }
    }
}

impl<K: Copy + Eq + Hash> StackOrder<K> {
    /// Add a window that has just appeared. It goes above everything at or below its `z_index`, so
    /// among equals it is on top.
    pub fn insert(&mut self, key: K, z_index: i32) -> Restack<K> {
        self.remove(key);
        let index = self.entries.partition_point(|&(_, z)| z <= z_index);
        self.entries.insert(index, (key, z_index));
        self.z_indexes.insert(key, z_index);
        match self.entries.get(index + 1) {
            Some(&(above, _)) => Restack::Below(above),
            None => Restack::Raise,
        }
    }

    /// Change a shown window's `z_index`. It moves to the top of its new group, even when the
    /// number is unchanged, so setting the same `z_index` again brings it above its equals.
    /// `None` if the window isn't in the model (not shown yet, or already closed).
    pub fn set_z_index(&mut self, key: K, z_index: i32) -> Option<Restack<K>> {
        self.contains(key).then(|| self.insert(key, z_index))
    }

    /// The user clicked `key`, or it was given focus. That brings it above its equals, as a click
    /// on a popup always has, but never above a higher `z_index`.
    ///
    /// Where the system raised it already (X11, macOS) the returned restack puts it back under
    /// the windows that outrank it. Where the engine vetoes the system's raise (Windows) it is
    /// the raise among equals. `Raise` covers both when nothing outranks it.
    pub fn raised_by_system(&mut self, key: K) -> Restack<K> {
        match self.z_index(key) {
            Some(z_index) => self.insert(key, z_index),
            None => Restack::Nothing,
        }
    }

    pub fn remove(&mut self, key: K) {
        if let Some(z_index) = self.z_indexes.remove(&key) {
            // Only its group needs searching.
            let start = self.entries.partition_point(|&(_, z)| z < z_index);
            if let Some(offset) = self.entries[start..].iter().position(|&(k, _)| k == key) {
                self.entries.remove(start + offset);
            }
        }
    }

    pub fn z_index(&self, key: K) -> Option<i32> {
        self.z_indexes.get(&key).copied()
    }

    pub fn contains(&self, key: K) -> bool {
        self.z_indexes.contains_key(&key)
    }

    /// What has to move, in the order to do it, to put the window system's order (`observed`,
    /// bottom to top; keys not in the model are ignored) back to the model's. Only windows in
    /// `observed` are moved or moved next to: one the window system hasn't listed yet (it was
    /// only just created) is still on its way to its place.
    ///
    /// The window manager may raise a popup above its equals, as a click always has: when the
    /// topmost popup on screen isn't the model's, that one was raised, and the model takes it to
    /// the top of its group (never above a higher `z_index`). Nothing else the window manager
    /// does is kept. Mutter, for one, drops a popup it raised earlier to the very bottom when
    /// another is clicked; taking that in among equals would sink it below its group. See
    /// [`plan_moves`] for how few moves putting it back takes.
    pub fn reconcile(&mut self, observed: &[K]) -> Vec<(K, Restack<K>)> {
        let current = self.ours(observed);
        let listed: HashSet<K> = current.iter().copied().collect();
        let top = self.keys().rev().find(|key| listed.contains(key));
        if let Some(&on_top) = current.last()
            && Some(on_top) != top
        {
            self.raised_by_system(on_top);
        }
        let target: Vec<K> = self.keys().filter(|key| listed.contains(key)).collect();
        plan_moves(&current, &target)
    }

    /// The windows of `observed` that are in the model, in the same order, each once.
    pub fn ours(&self, observed: &[K]) -> Vec<K> {
        let mut seen = HashSet::with_capacity(self.entries.len());
        observed
            .iter()
            .copied()
            .filter(|&key| self.contains(key) && seen.insert(key))
            .collect()
    }

    /// Bottom to top.
    pub fn keys(&self) -> impl DoubleEndedIterator<Item = K> + ExactSizeIterator + '_ {
        self.entries.iter().map(|&(k, _)| k)
    }

    /// The restacks that put `key` between its neighbours in the model, chosen so that every
    /// window manager carries them out the same way (see [`plan_moves`]). `above(a, b)` says
    /// whether `a` is above `b` on screen now, `None` if that isn't known.
    ///
    /// For X11, where a window that is shown, given a new `z_index` or clicked may be anywhere: a
    /// pooled window was parked wherever it last was, and Mutter maps a new one below the
    /// focused window rather than on top. [`StackOrder::insert`]'s restack assumes "below" means
    /// directly below, which Mutter ignores for a window that is lower already.
    ///
    /// The window on top goes directly above the one below it, and is only raised when it is
    /// the only one.
    ///
    /// One restack when it is known which side of its neighbours the window is on. When it
    /// isn't (a window so new that the window manager hasn't listed it yet), two: directly below
    /// the upper neighbour, which leaves it below that one wherever it was, then directly above
    /// the lower one, which Mutter only does if it is still below it.
    pub fn placement(&self, key: K, above: impl Fn(K, K) -> Option<bool>) -> Vec<Restack<K>> {
        let Some(index) = self.index_of(key) else {
            return Vec::new();
        };
        let upper = self.entries.get(index + 1).map(|&(k, _)| k);
        let lower = index.checked_sub(1).map(|i| self.entries[i].0);
        match (upper, lower) {
            (None, None) => vec![Restack::Raise],
            // Directly above the top one rather than raised: on Mutter, raising a dock can drop
            // another, raised earlier, to the very bottom.
            (None, Some(lower)) => match above(lower, key) {
                Some(false) => Vec::new(),
                _ => vec![Restack::Above(lower)],
            },
            (Some(upper), None) => match above(key, upper) {
                Some(false) => Vec::new(),
                _ => vec![Restack::Below(upper)],
            },
            (Some(upper), Some(lower)) => match (above(key, upper), above(lower, key)) {
                (Some(true), _) => vec![Restack::Below(upper)],
                (Some(false), Some(true)) => vec![Restack::Above(lower)],
                (Some(false), Some(false)) => Vec::new(),
                _ => vec![Restack::Below(upper), Restack::Above(lower)],
            },
        }
    }

    fn index_of(&self, key: K) -> Option<usize> {
        let z_index = self.z_index(key)?;
        let start = self.entries.partition_point(|&(_, z)| z < z_index);
        self.entries[start..]
            .iter()
            .position(|&(k, _)| k == key)
            .map(|offset| start + offset)
    }
}

/// X11: the orders the window manager should show, one after another, while it carries out the
/// restacks the engine sent it: each the engine's windows only, bottom to top, oldest first.
///
/// The window manager applies restacks one at a time and may publish its order after each
/// (Mutter does), so an order on the way to the engine's is no reason to correct anything. Any
/// other order is the window manager's own doing (a click raise, say) and can be corrected at
/// once, rather than after waiting to see whether the engine's restacks land.
#[derive(Debug)]
pub struct Expected<K> {
    /// Each with the set of its windows, to compare it with what is seen.
    states: VecDeque<(Vec<K>, HashSet<K>)>,
}

impl<K> Default for Expected<K> {
    fn default() -> Self {
        Self {
            states: VecDeque::new(),
        }
    }
}

/// What an order the window manager published means, next to what was [`Expected`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// It is the last order expected: everything sent has landed.
    Arrived,
    /// It is one on the way there: further on than the last one seen (`true`), or the same.
    Partway(bool),
    /// It isn't one of them, or nothing was expected.
    Unexpected,
}

/// More than this many orders on the way are not worth keeping: a burst that long (a mode
/// showing dozens of windows in one go) only has to end in the right order.
const MAX_EXPECTED: usize = 64;

impl<K: Copy + Eq + Hash> Expected<K> {
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    pub fn clear(&mut self) {
        self.states.clear();
    }

    /// The window manager should show `state` next, after the ones already expected.
    pub fn push(&mut self, state: Vec<K>) {
        if self.last() == Some(state.as_slice()) {
            return;
        }
        if self.states.len() == MAX_EXPECTED {
            self.states.pop_front();
        }
        let members = state.iter().copied().collect();
        self.states.push_back((state, members));
    }

    /// The last order expected, if anything is on the way.
    pub fn last(&self) -> Option<&[K]> {
        self.states.back().map(|(state, _)| state.as_slice())
    }

    /// The window manager now shows `observed` (bottom to top, any windows). Each expected order
    /// is compared on the windows both have: one from before a window was shown still matches
    /// while the new window is wherever it was parked, and a window too new for the window
    /// manager to have listed yet doesn't stop anything matching.
    pub fn seen(&mut self, observed: &[K]) -> Seen {
        let listed: HashSet<K> = observed.iter().copied().collect();
        let mut matched = None;
        for (index, (state, members)) in self.states.iter().enumerate().rev() {
            if observed
                .iter()
                .filter(|key| members.contains(key))
                .eq(state.iter().filter(|key| listed.contains(key)))
            {
                matched = Some(index);
                break;
            }
        }
        match matched {
            Some(index) if index + 1 == self.states.len() => {
                self.states.clear();
                Seen::Arrived
            }
            Some(index) => {
                self.states.drain(..index);
                Seen::Partway(index > 0)
            }
            None => Seen::Unexpected,
        }
    }

    /// `key` has gone (its window closed).
    pub fn forget(&mut self, key: K) {
        for (state, members) in &mut self.states {
            if members.remove(&key) {
                state.retain(|&k| k != key);
            }
        }
    }
}

/// The restacks that turn `current` into `target` (both bottom to top, the same keys), in the
/// order to make them, valid for every window manager.
///
/// Window managers don't agree on what "below that window" means. The X server, KWin and xfwm4
/// put the window directly below it. Mutter only does so when the window is above it now: one
/// already lower down stays where it is (`meta_window_stack_just_below`). "Above" likewise:
/// Mutter only moves a window that is below the sibling now.
///
/// So every move here is one that both agree on: a window goes directly below a sibling it is
/// above, or directly above one it is below. A longest run of windows already in target order
/// stays put; they are "placed". Each other window, in turn, belongs between its nearest placed
/// neighbours in the target. If it is above the upper one it goes directly below it, if it is
/// below the lower one directly above it, and otherwise it is between them already and needn't
/// move. Then it is placed too. Every window moves at most once, so this is the fewest moves
/// there can be, and no window is ever raised to the top: on Mutter, raising a dock makes it drop
/// one it raised earlier to the bottom, which then needs correcting in turn.
///
/// O(n log n) to find what stays, then O(n) per move.
fn plan_moves<K: Copy + Eq + Hash>(current: &[K], target: &[K]) -> Vec<(K, Restack<K>)> {
    if current == target {
        return Vec::new();
    }
    let rank: HashMap<K, usize> = target.iter().enumerate().map(|(i, &k)| (k, i)).collect();
    let ranks: Vec<usize> = current.iter().map(|key| rank[key]).collect();
    let mut placed: BTreeSet<usize> = longest_increasing(&ranks)
        .into_iter()
        .map(|at| ranks[at])
        .collect();

    // `current` as the moves so far leave it.
    let mut order = current.to_vec();
    let position = |order: &[K], key: K| order.iter().position(|&k| k == key).expect("same keys");
    let mut moves = Vec::new();
    for (index, &key) in target.iter().enumerate() {
        if placed.contains(&index) {
            continue;
        }
        let at = position(&order, key);
        let above = placed.range(index + 1..).next().map(|&i| target[i]);
        let below = placed.range(..index).next_back().map(|&i| target[i]);
        let restack = match (above, below) {
            (Some(above), _) if at > position(&order, above) => Restack::Below(above),
            (_, Some(below)) if at < position(&order, below) => Restack::Above(below),
            _ => Restack::Nothing,
        };
        if restack != Restack::Nothing {
            apply_restack(&mut order, key, restack);
            moves.push((key, restack));
        }
        placed.insert(index);
    }
    debug_assert!(order == target, "planned moves don't reach the target");
    moves
}

/// What `restack` does to `order` (bottom to top) when the window manager carries it out, for a
/// restack from [`plan_moves`] or [`StackOrder`], which every window manager agrees on.
pub fn apply_restack<K: Copy + PartialEq>(order: &mut Vec<K>, key: K, restack: Restack<K>) {
    let Some(from) = order.iter().position(|&k| k == key) else {
        return;
    };
    match restack {
        Restack::Raise => {
            order.remove(from);
            order.push(key);
        }
        Restack::Below(sibling) | Restack::Above(sibling) => {
            if !order.contains(&sibling) {
                return;
            }
            order.remove(from);
            let to = order
                .iter()
                .position(|&k| k == sibling)
                .expect("still there");
            let above = matches!(restack, Restack::Above(_));
            order.insert(if above { to + 1 } else { to }, key);
        }
        Restack::Nothing => {}
    }
}

/// The indexes of a longest strictly increasing run (not necessarily contiguous) of `values`.
/// O(n log n).
fn longest_increasing(values: &[usize]) -> Vec<usize> {
    // tails[len - 1]: index of the value ending the best run of that length found so far (the
    // smallest such value); previous[i]: the index before i in its run.
    let mut tails: Vec<usize> = Vec::new();
    let mut previous: Vec<Option<usize>> = vec![None; values.len()];
    for (i, &value) in values.iter().enumerate() {
        let len = tails.partition_point(|&t| values[t] < value);
        previous[i] = len.checked_sub(1).map(|l| tails[l]);
        if len == tails.len() {
            tails.push(i);
        } else {
            tails[len] = i;
        }
    }
    let mut run = Vec::with_capacity(tails.len());
    let mut at = tails.last().copied();
    while let Some(i) = at {
        run.push(i);
        at = previous[i];
    }
    run.reverse();
    run
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(stack: &StackOrder<char>) -> String {
        stack.keys().collect()
    }

    #[test]
    fn equal_z_indexes_stack_newest_on_top() {
        let mut stack = StackOrder::default();
        assert_eq!(stack.insert('a', 0), Restack::Raise);
        assert_eq!(stack.insert('b', 0), Restack::Raise);
        assert_eq!(stack.insert('c', 0), Restack::Raise);
        assert_eq!(order(&stack), "abc");
    }

    #[test]
    fn a_lower_window_shown_later_goes_under_the_higher_ones() {
        let mut stack = StackOrder::default();
        stack.insert('a', 2);
        assert_eq!(stack.insert('b', 0), Restack::Below('a'));
        assert_eq!(stack.insert('c', 1), Restack::Below('a'));
        // Among equals the newest is on top, so `d` goes above `b` and under `c`.
        assert_eq!(stack.insert('d', 0), Restack::Below('c'));
        assert_eq!(order(&stack), "bdca");
    }

    #[test]
    fn changing_a_z_index_moves_the_window_to_the_top_of_its_new_group() {
        let mut stack = StackOrder::default();
        for (key, z) in [('a', 2), ('b', 0), ('c', 1), ('d', 0)] {
            stack.insert(key, z);
        }
        assert_eq!(stack.set_z_index('b', 3), Some(Restack::Raise));
        assert_eq!(order(&stack), "dcab");
        assert_eq!(stack.set_z_index('a', -1), Some(Restack::Below('d')));
        assert_eq!(order(&stack), "adcb");
        // The same number again: on top of its equals.
        stack.insert('e', -1);
        assert_eq!(stack.set_z_index('a', -1), Some(Restack::Below('d')));
        assert_eq!(order(&stack), "eadcb");
    }

    #[test]
    fn a_window_not_shown_has_nothing_to_restack() {
        let mut stack = StackOrder::default();
        stack.insert('a', 0);
        assert_eq!(stack.set_z_index('b', 1), None);
        stack.remove('a');
        assert_eq!(stack.set_z_index('a', 1), None);
        assert_eq!(order(&stack), "");
    }

    #[test]
    fn a_system_raise_is_undone_only_as_far_as_a_higher_z_index() {
        let mut stack = StackOrder::default();
        for (key, z) in [('a', 0), ('b', 0), ('c', 5)] {
            stack.insert(key, z);
        }
        // The user clicked `a`: it may go above `b`, but not above `c`.
        assert_eq!(stack.raised_by_system('a'), Restack::Below('c'));
        assert_eq!(order(&stack), "bac");
        // The top window stays on top.
        assert_eq!(stack.raised_by_system('c'), Restack::Raise);
        assert_eq!(order(&stack), "bac");
        assert_eq!(stack.raised_by_system('x'), Restack::Nothing);
    }

    fn stack_of(windows: &[(char, i32)]) -> StackOrder<char> {
        let mut stack = StackOrder::default();
        for &(key, z) in windows {
            stack.insert(key, z);
        }
        stack
    }

    fn observe(stack: &mut StackOrder<char>, screen: &str) -> Vec<(char, Restack<char>)> {
        stack.reconcile(&screen.chars().collect::<Vec<_>>())
    }

    #[test]
    fn a_screen_in_order_needs_no_moves() {
        let mut stack = stack_of(&[('a', 0), ('b', 0), ('c', 1)]);
        assert_eq!(observe(&mut stack, "abc"), vec![]);
        // Windows that aren't popups (or are parked) are ignored.
        assert_eq!(observe(&mut stack, "xaybcz"), vec![]);
    }

    #[test]
    fn a_raise_among_equals_is_adopted() {
        let mut stack = stack_of(&[('a', 0), ('b', 1), ('c', 1)]);
        assert_eq!(observe(&mut stack, "acb"), vec![]);
        assert_eq!(order(&stack), "acb");
    }

    #[test]
    fn a_window_the_window_manager_lowered_is_put_back() {
        // Mutter dropped `b` to the bottom when `c` was clicked.
        let mut stack = stack_of(&[('a', 0), ('b', 1), ('c', 1)]);
        assert_eq!(observe(&mut stack, "bac"), vec![('b', Restack::Above('a'))]);
        assert_eq!(order(&stack), "abc");
        // Among equals too.
        let mut stack = stack_of(&[('a', 0), ('b', 0), ('c', 1)]);
        assert_eq!(observe(&mut stack, "bac"), vec![('b', Restack::Above('a'))]);
        assert_eq!(order(&stack), "abc");
    }

    #[test]
    fn a_window_raised_too_far_goes_back_to_the_top_of_its_group() {
        let mut stack = stack_of(&[('a', 0), ('b', 0), ('c', 1), ('d', 2)]);
        // `a` was clicked and the window manager put it on top of everything: one move down.
        assert_eq!(
            observe(&mut stack, "bcda"),
            vec![('a', Restack::Below('c'))]
        );
        assert_eq!(order(&stack), "bacd");
    }

    #[test]
    fn a_click_on_mutter_takes_two_moves_however_many_windows_there_are() {
        // Mutter raised `c` (z 0) to the top and dropped `x`, raised before, to the bottom. One
        // has to go down and one up, so neither "below" nor "above" alone would do.
        let mut stack = stack_of(&[('a', 0), ('b', 0), ('c', 0), ('x', 1), ('y', 1), ('z', 1)]);
        let moves = observe(&mut stack, "xabyzc");
        assert_eq!(order(&stack), "abcxyz");
        assert_eq!(
            moves,
            vec![('c', Restack::Below('y')), ('x', Restack::Above('c'))]
        );
    }

    #[test]
    fn a_window_that_has_to_go_up_moves_above_its_new_neighbour() {
        // Mutter wouldn't move `d` "below e": it is below `e` already, just not directly.
        let mut stack = stack_of(&[('a', 0), ('d', 2), ('e', 2)]);
        assert_eq!(observe(&mut stack, "dae"), vec![('d', Restack::Above('a'))]);
        assert_eq!(order(&stack), "ade");
        // Seen on GNOME: `8` has to go above `t`, and Mutter ignored "8 below g".
        let mut stack = stack_of(&[('c', 0), ('4', 0), ('8', 1), ('t', 0), ('g', 1), ('o', 1)]);
        let moves = stack.reconcile(&"c48tgo".chars().collect::<Vec<_>>());
        assert_eq!(order(&stack), "c4t8go");
        assert_eq!(moves, vec![('8', Restack::Above('t'))]);
    }

    /// Every order of a small stack is put right, whatever "below" means to the window manager.
    #[test]
    fn every_order_is_corrected_under_either_meaning_of_below() {
        fn permutations(items: &[char]) -> Vec<Vec<char>> {
            if items.len() <= 1 {
                return vec![items.to_vec()];
            }
            let mut all = Vec::new();
            for (i, &first) in items.iter().enumerate() {
                let mut rest = items.to_vec();
                rest.remove(i);
                for mut tail in permutations(&rest) {
                    tail.insert(0, first);
                    all.push(tail);
                }
            }
            all
        }
        let windows = [('a', 0), ('b', 0), ('c', 1), ('d', 1), ('e', 2), ('f', 0)];
        let keys: Vec<char> = windows.iter().map(|&(k, _)| k).collect();
        for observed in permutations(&keys) {
            let mut stack = stack_of(&windows);
            let moves = stack.reconcile(&observed);
            let target: Vec<char> = stack.keys().collect();
            let zs: Vec<i32> = target.iter().map(|&k| stack.z_index(k).unwrap()).collect();
            assert!(
                zs.windows(2).all(|w| w[0] <= w[1]),
                "{observed:?} -> {target:?}"
            );
            for wm in [Wm::Directly, Wm::Mutter] {
                assert_eq!(
                    apply(&observed, &moves, wm),
                    target,
                    "{observed:?} with {wm:?}: {moves:?}"
                );
            }
        }
    }

    #[test]
    fn windows_not_listed_yet_are_left_alone() {
        let mut stack = stack_of(&[('a', 0), ('b', 1), ('c', 1)]);
        // `c` is so new the window system doesn't list it yet.
        assert_eq!(observe(&mut stack, "ba"), vec![('b', Restack::Above('a'))]);
        assert_eq!(observe(&mut stack, "a"), vec![]);
        // A raise among the windows listed is still taken in, and undone as far as a higher
        // `z_index`: `a` was clicked, and `d` isn't listed yet.
        let mut stack = stack_of(&[('a', 0), ('b', 0), ('c', 1), ('d', 1)]);
        assert_eq!(observe(&mut stack, "bca"), vec![('c', Restack::Above('a'))]);
        assert_eq!(order(&stack), "bacd");
    }

    #[test]
    fn longest_increasing_run() {
        let values = [3, 0, 4, 1, 5, 2, 6];
        let run = longest_increasing(&values);
        assert_eq!(run.len(), 4, "{run:?}");
        assert!(
            run.windows(2)
                .all(|w| w[0] < w[1] && values[w[0]] < values[w[1]])
        );
    }

    /// Larger stacks, scrambled in the ways window managers do it and at random, are put right
    /// in the fewest moves, under either meaning of "below".
    #[test]
    fn large_stacks_are_corrected_in_the_fewest_moves() {
        // A small deterministic generator, so failures repeat.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        for round in 0..300 {
            let n = 2 + next(200);
            let levels = 1 + next(4);
            let mut stack = StackOrder::default();
            for key in 0..n as u32 {
                stack.insert(key, next(levels) as i32);
            }
            let mut observed: Vec<u32> = stack.keys().collect();
            for _ in 0..1 + next(4) {
                let from = next(n);
                let key = observed.remove(from);
                let to = next(n);
                observed.insert(to, key);
            }
            let moves = stack.reconcile(&observed);
            let target: Vec<u32> = stack.keys().collect();
            for wm in [Wm::Directly, Wm::Mutter] {
                assert_eq!(
                    apply(&observed, &moves, wm),
                    target,
                    "round {round} with {wm:?}"
                );
            }
            let ranks: Vec<usize> = observed
                .iter()
                .map(|key| target.iter().position(|k| k == key).unwrap())
                .collect();
            assert_eq!(
                moves.len(),
                n - longest_increasing(&ranks).len(),
                "round {round}"
            );
            assert!(
                moves.iter().all(|&(_, r)| r != Restack::Raise),
                "round {round}"
            );
        }
    }

    #[test]
    fn placement_moves_towards_the_neighbour_the_window_is_on_the_wrong_side_of() {
        let stack = stack_of(&[('a', 0), ('b', 0), ('c', 1)]);
        let screen = |order: &'static str| {
            move |x: char, y: char| match (order.find(x), order.find(y)) {
                (Some(x), Some(y)) => Some(x > y),
                _ => None,
            }
        };
        // `b` belongs between `a` and `c`.
        assert_eq!(
            stack.placement('b', screen("acb")),
            vec![Restack::Below('c')]
        );
        assert_eq!(
            stack.placement('b', screen("bac")),
            vec![Restack::Above('a')]
        );
        assert_eq!(stack.placement('b', screen("abxc")), vec![]);
        // Not listed yet: below its upper neighbour, then above its lower one.
        assert_eq!(
            stack.placement('b', screen("ac")),
            vec![Restack::Below('c'), Restack::Above('a')]
        );
        // The top window goes above the one below it; the bottom one only has an upper
        // neighbour.
        assert_eq!(
            stack.placement('c', screen("cab")),
            vec![Restack::Above('b')]
        );
        assert_eq!(
            stack.placement('c', screen("acb")),
            vec![Restack::Above('b')]
        );
        assert_eq!(stack.placement('c', screen("abc")), vec![]);
        assert_eq!(
            stack.placement('c', screen("ab")),
            vec![Restack::Above('b')]
        );
        assert_eq!(
            stack_of(&[('a', 0)]).placement('a', screen("")),
            vec![Restack::Raise]
        );
        assert_eq!(
            stack.placement('a', screen("bca")),
            vec![Restack::Below('b')]
        );
        assert_eq!(stack.placement('a', screen("abc")), vec![]);
        assert_eq!(
            stack.placement('a', screen("bc")),
            vec![Restack::Below('b')]
        );
        assert_eq!(stack.placement('x', screen("abc")), vec![]);

        // Wherever a window not listed yet really is, the two restacks put it in place.
        for start in ["bac", "abc", "acb"] {
            let observed: Vec<char> = start.chars().collect();
            let moves: Vec<(char, Restack<char>)> = stack
                .placement('b', screen("ac"))
                .into_iter()
                .map(|r| ('b', r))
                .collect();
            for wm in [Wm::Directly, Wm::Mutter] {
                assert_eq!(
                    apply(&observed, &moves, wm),
                    vec!['a', 'b', 'c'],
                    "{start} {wm:?}"
                );
            }
        }
    }

    #[test]
    fn orders_on_the_way_to_the_expected_one_are_recognised() {
        let mut expected = Expected::default();
        assert_eq!(expected.seen(&['a', 'b']), Seen::Unexpected);
        for state in ["cab", "acb", "abc"] {
            expected.push(state.chars().collect());
        }
        // Other windows, and windows the orders don't have, are ignored.
        assert_eq!(expected.seen(&['c', 'a', 'b']), Seen::Partway(false));
        assert_eq!(
            expected.seen(&"xacnb".chars().collect::<Vec<_>>()),
            Seen::Partway(true)
        );
        assert_eq!(expected.seen(&['c', 'a', 'b']), Seen::Unexpected);
        assert_eq!(expected.seen(&['a', 'b', 'c']), Seen::Arrived);
        assert!(expected.is_empty());

        // An order from before a window was shown matches wherever that window is.
        expected.push(vec!['a', 'b']);
        expected.push(vec!['a', 'n', 'b']);
        assert_eq!(expected.seen(&['n', 'a', 'b']), Seen::Partway(false));
        assert_eq!(expected.seen(&['a', 'n', 'b']), Seen::Arrived);

        // A window the window manager hasn't listed yet doesn't stop the rest matching.
        expected.push(vec!['b', 'a']);
        expected.push(vec!['a', 'm', 'b']);
        assert_eq!(expected.seen(&['b', 'a']), Seen::Partway(false));
        assert_eq!(expected.seen(&['a', 'b']), Seen::Arrived);

        expected.push(vec!['a', 'c', 'b']);
        expected.forget('c');
        assert_eq!(expected.seen(&['a', 'b']), Seen::Arrived);
    }

    /// What "put this window below (or above) that one" does.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Wm {
        /// Directly below it: the X server, KWin, xfwm4.
        Directly,
        /// Directly below it, but only if it is above it now (and the other way round): Mutter.
        Mutter,
    }

    /// `order` (bottom to top) after `moves`.
    fn apply<K: Copy + PartialEq>(order: &[K], moves: &[(K, Restack<K>)], wm: Wm) -> Vec<K> {
        let mut order = order.to_vec();
        for &(key, restack) in moves {
            let from = order.iter().position(|&k| k == key);
            let to = match restack {
                Restack::Below(s) | Restack::Above(s) => order.iter().position(|&k| k == s),
                _ => None,
            };
            if let (Wm::Mutter, Some(from), Some(to)) = (wm, from, to)
                && (from < to) != matches!(restack, Restack::Above(_))
            {
                continue;
            }
            apply_restack(&mut order, key, restack);
        }
        order
    }
}
