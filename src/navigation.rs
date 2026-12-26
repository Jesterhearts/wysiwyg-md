use std::collections::VecDeque;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;

use crate::tabs::TabId;

pub const HISTORY_LIMIT: usize = 100;
pub const ROAM_LINE_THRESHOLD: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Back,
    Forward,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub tab_id: TabId,
    pub path: Option<PathBuf>,
    pub offset: usize,
}

impl Location {
    pub fn same_spot(
        &self,
        other: &Self,
    ) -> bool {
        self.tab_id == other.tab_id && self.offset == other.offset
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AnchorKind {
    // A committed stop such as a jump target, edit site, or starting spot.
    Pinned,
    // An in-progress sequential keyboard move. Further sequential moves in the
    // same tab update this stop in place rather than recording every row.
    MotionRoaming,
    // An in-progress incremental search preview. Holds any forward branch that
    // existed before the preview started so a miss that restores the search
    // origin also restores the prior forward history.
    FindRoaming { stashed_forward: Vec<Location> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Current {
    location: Location,
    kind: AnchorKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Empty,
    Active {
        back: VecDeque<Location>,
        current: Current,
        forward: Vec<Location>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NavigationHistory {
    state: State,
}

pub fn adjust_offset(
    offset: usize,
    range: &Range<usize>,
    inserted_len: usize,
) -> usize {
    if range.end <= offset {
        offset - range.len() + inserted_len
    } else if offset < range.start {
        offset
    } else {
        range.start
    }
}

fn push_back(
    back: &mut VecDeque<Location>,
    location: Location,
) {
    if back.back().is_some_and(|last| last.same_spot(&location)) {
        return;
    }
    if back.len() == HISTORY_LIMIT {
        back.pop_front();
    }
    back.push_back(location);
}

fn push_forward(
    forward: &mut Vec<Location>,
    location: Location,
) {
    if forward.last().is_some_and(|last| last.same_spot(&location)) {
        return;
    }
    if forward.len() == HISTORY_LIMIT {
        forward.remove(0);
    }
    forward.push(location);
}

fn dedup_deque(entries: &mut VecDeque<Location>) {
    let mut write = 0;
    for read in 0..entries.len() {
        let duplicate = write > 0 && entries[write - 1].same_spot(&entries[read]);
        if !duplicate {
            if write != read {
                entries[write] = entries[read].clone();
            }
            write += 1;
        }
    }
    entries.truncate(write);
}

fn dedup_vec(entries: &mut Vec<Location>) {
    let mut write = 0;
    for read in 0..entries.len() {
        let duplicate = write > 0 && entries[write - 1].same_spot(&entries[read]);
        if !duplicate {
            if write != read {
                entries[write] = entries[read].clone();
            }
            write += 1;
        }
    }
    entries.truncate(write);
}

impl NavigationHistory {
    pub fn with_initial(location: Location) -> Self {
        Self {
            state: State::Active {
                back: VecDeque::new(),
                current: Current {
                    location,
                    kind: AnchorKind::Pinned,
                },
                forward: Vec::new(),
            },
        }
    }

    pub fn current_offset_in(
        &self,
        tab_id: TabId,
    ) -> Option<usize> {
        match &self.state {
            State::Active { current, .. } if current.location.tab_id == tab_id => {
                Some(current.location.offset)
            }
            _ => None,
        }
    }

    pub fn peek(
        &self,
        direction: Direction,
    ) -> Option<&Location> {
        let State::Active { back, forward, .. } = &self.state else {
            return None;
        };
        match direction {
            Direction::Back => back.back(),
            Direction::Forward => forward.last(),
        }
    }

    pub fn discard_next(
        &mut self,
        direction: Direction,
    ) {
        let State::Active { back, forward, .. } = &mut self.state else {
            return;
        };
        match direction {
            Direction::Back => {
                back.pop_back();
            }
            Direction::Forward => {
                forward.pop();
            }
        }
    }

    pub fn commit_step(
        &mut self,
        direction: Direction,
        live_origin: Location,
        resolved_target: Location,
    ) {
        let State::Active {
            back,
            current,
            forward,
        } = &mut self.state
        else {
            self.state = State::Active {
                back: VecDeque::new(),
                current: Current {
                    location: resolved_target,
                    kind: AnchorKind::Pinned,
                },
                forward: Vec::new(),
            };
            return;
        };
        match direction {
            Direction::Back => {
                back.pop_back();
                push_forward(forward, live_origin);
            }
            Direction::Forward => {
                forward.pop();
                push_back(back, live_origin);
            }
        }
        *current = Current {
            location: resolved_target,
            kind: AnchorKind::Pinned,
        };
    }

    pub fn record_jump(
        &mut self,
        origin: Location,
        destination: Location,
        line_distance: impl Fn(usize, usize) -> usize,
    ) {
        if origin.same_spot(&destination) {
            return;
        }
        match &mut self.state {
            State::Empty => {
                let mut back = VecDeque::new();
                push_back(&mut back, origin);
                self.state = State::Active {
                    back,
                    current: Current {
                        location: destination,
                        kind: AnchorKind::Pinned,
                    },
                    forward: Vec::new(),
                };
            }
            State::Active {
                back,
                current,
                forward,
            } => {
                sync_origin_before_push(back, current, origin, &line_distance);
                let departing = current.location.clone();
                push_back(back, departing);
                *current = Current {
                    location: destination,
                    kind: AnchorKind::Pinned,
                };
                forward.clear();
            }
        }
    }

    pub fn record_find_preview(
        &mut self,
        origin: Location,
        destination: Location,
        line_distance: impl Fn(usize, usize) -> usize,
    ) {
        if origin.same_spot(&destination) {
            return;
        }
        match &mut self.state {
            State::Empty => {
                let mut back = VecDeque::new();
                push_back(&mut back, origin);
                self.state = State::Active {
                    back,
                    current: Current {
                        location: destination,
                        kind: AnchorKind::FindRoaming {
                            stashed_forward: Vec::new(),
                        },
                    },
                    forward: Vec::new(),
                };
            }
            State::Active {
                back,
                current,
                forward,
            } => {
                if matches!(current.kind, AnchorKind::FindRoaming { .. })
                    && current.location.tab_id == destination.tab_id
                {
                    if back.back().is_some_and(|last| last.same_spot(&destination)) {
                        rollback_find_roam(back, current, forward);
                    } else {
                        current.location = destination;
                    }
                    return;
                }
                sync_origin_before_push(back, current, origin, &line_distance);
                let departing = current.location.clone();
                push_back(back, departing);
                let stashed_forward = std::mem::take(forward);
                *current = Current {
                    location: destination,
                    kind: AnchorKind::FindRoaming { stashed_forward },
                };
            }
        }
    }

    pub fn restore_find_roam(
        &mut self,
        restored: Location,
    ) {
        let State::Active {
            back,
            current,
            forward,
        } = &mut self.state
        else {
            return;
        };
        if matches!(current.kind, AnchorKind::FindRoaming { .. })
            && back.back().is_some_and(|last| last.same_spot(&restored))
        {
            rollback_find_roam(back, current, forward);
        } else if matches!(current.kind, AnchorKind::FindRoaming { .. })
            && current.location.tab_id == restored.tab_id
        {
            current.location = restored;
        }
    }

    pub fn pin_current(&mut self) {
        if let State::Active { current, .. } = &mut self.state {
            current.kind = AnchorKind::Pinned;
        }
    }

    pub fn record_motion(
        &mut self,
        destination: Location,
        line_distance: impl Fn(usize, usize) -> usize,
    ) {
        match &mut self.state {
            State::Empty => {
                self.state = State::Active {
                    back: VecDeque::new(),
                    current: Current {
                        location: destination,
                        kind: AnchorKind::Pinned,
                    },
                    forward: Vec::new(),
                };
            }
            State::Active {
                back,
                current,
                forward,
            } => {
                if current.location.tab_id != destination.tab_id {
                    let departing = current.location.clone();
                    push_back(back, departing);
                    *current = Current {
                        location: destination,
                        kind: AnchorKind::MotionRoaming,
                    };
                    forward.clear();
                    return;
                }
                if current.kind == AnchorKind::MotionRoaming {
                    current.location = destination;
                    return;
                }
                if line_distance(current.location.offset, destination.offset) >= ROAM_LINE_THRESHOLD
                {
                    let departing = current.location.clone();
                    push_back(back, departing);
                    *current = Current {
                        location: destination,
                        kind: AnchorKind::MotionRoaming,
                    };
                    forward.clear();
                }
            }
        }
    }

    pub fn record_edit(
        &mut self,
        location: Location,
        line_distance: impl Fn(usize, usize) -> usize,
    ) {
        match &mut self.state {
            State::Empty => {
                self.state = State::Active {
                    back: VecDeque::new(),
                    current: Current {
                        location,
                        kind: AnchorKind::Pinned,
                    },
                    forward: Vec::new(),
                };
            }
            State::Active {
                back,
                current,
                forward,
            } => {
                if current.location.tab_id != location.tab_id {
                    let departing = current.location.clone();
                    push_back(back, departing);
                    *current = Current {
                        location,
                        kind: AnchorKind::Pinned,
                    };
                    forward.clear();
                    return;
                }
                if current.kind != AnchorKind::Pinned
                    || line_distance(current.location.offset, location.offset) < ROAM_LINE_THRESHOLD
                {
                    current.location = location;
                    current.kind = AnchorKind::Pinned;
                } else {
                    let departing = current.location.clone();
                    push_back(back, departing);
                    *current = Current {
                        location,
                        kind: AnchorKind::Pinned,
                    };
                    forward.clear();
                }
            }
        }
    }

    pub fn adjust_after_edit(
        &mut self,
        tab_id: TabId,
        range: &Range<usize>,
        inserted_len: usize,
    ) {
        let State::Active {
            back,
            current,
            forward,
        } = &mut self.state
        else {
            return;
        };
        for entry in back.iter_mut() {
            if entry.tab_id == tab_id {
                entry.offset = adjust_offset(entry.offset, range, inserted_len);
            }
        }
        if current.location.tab_id == tab_id {
            current.location.offset = adjust_offset(current.location.offset, range, inserted_len);
        }
        if let AnchorKind::FindRoaming { stashed_forward } = &mut current.kind {
            for entry in stashed_forward.iter_mut() {
                if entry.tab_id == tab_id {
                    entry.offset = adjust_offset(entry.offset, range, inserted_len);
                }
            }
            dedup_vec(stashed_forward);
        }
        for entry in forward.iter_mut() {
            if entry.tab_id == tab_id {
                entry.offset = adjust_offset(entry.offset, range, inserted_len);
            }
        }
        dedup_deque(back);
        dedup_vec(forward);
    }

    pub fn clamp_tab(
        &mut self,
        tab_id: TabId,
        max_offset: usize,
        new_cursor: usize,
    ) {
        let State::Active {
            back,
            current,
            forward,
        } = &mut self.state
        else {
            return;
        };
        for entry in back.iter_mut() {
            if entry.tab_id == tab_id {
                entry.offset = entry.offset.min(max_offset);
            }
        }
        if current.location.tab_id == tab_id {
            current.location.offset = new_cursor;
        }
        if let AnchorKind::FindRoaming { stashed_forward } = &mut current.kind {
            for entry in stashed_forward.iter_mut() {
                if entry.tab_id == tab_id {
                    entry.offset = entry.offset.min(max_offset);
                }
            }
            dedup_vec(stashed_forward);
        }
        for entry in forward.iter_mut() {
            if entry.tab_id == tab_id {
                entry.offset = entry.offset.min(max_offset);
            }
        }
        dedup_deque(back);
        dedup_vec(forward);
    }

    pub fn update_tab_path(
        &mut self,
        tab_id: TabId,
        path: &Path,
    ) {
        let State::Active {
            back,
            current,
            forward,
        } = &mut self.state
        else {
            return;
        };
        for entry in back.iter_mut() {
            if entry.tab_id == tab_id {
                entry.path = Some(path.to_path_buf());
            }
        }
        if current.location.tab_id == tab_id {
            current.location.path = Some(path.to_path_buf());
        }
        if let AnchorKind::FindRoaming { stashed_forward } = &mut current.kind {
            for entry in stashed_forward.iter_mut() {
                if entry.tab_id == tab_id {
                    entry.path = Some(path.to_path_buf());
                }
            }
        }
        for entry in forward.iter_mut() {
            if entry.tab_id == tab_id {
                entry.path = Some(path.to_path_buf());
            }
        }
    }

    pub fn rebind_tab(
        &mut self,
        old_id: TabId,
        new_id: TabId,
        path: Option<&Path>,
    ) {
        let State::Active {
            back,
            current,
            forward,
        } = &mut self.state
        else {
            return;
        };
        let update = |entry: &mut Location| {
            if entry.tab_id == old_id {
                entry.tab_id = new_id;
                if let Some(path) = path {
                    entry.path = Some(path.to_path_buf());
                }
            }
        };
        for entry in back.iter_mut() {
            update(entry);
        }
        update(&mut current.location);
        if let AnchorKind::FindRoaming { stashed_forward } = &mut current.kind {
            for entry in stashed_forward.iter_mut() {
                update(entry);
            }
            dedup_vec(stashed_forward);
        }
        for entry in forward.iter_mut() {
            update(entry);
        }
        dedup_deque(back);
        dedup_vec(forward);
    }

    pub fn rebind_matching_path(
        &mut self,
        matches_path: impl Fn(&Path) -> bool,
        new_id: TabId,
        new_path: &Path,
    ) {
        let State::Active {
            back,
            current,
            forward,
        } = &mut self.state
        else {
            return;
        };
        let update = |entry: &mut Location| {
            if entry.path.as_deref().is_some_and(&matches_path) {
                entry.tab_id = new_id;
                entry.path = Some(new_path.to_path_buf());
            }
        };
        for entry in back.iter_mut() {
            update(entry);
        }
        update(&mut current.location);
        if let AnchorKind::FindRoaming { stashed_forward } = &mut current.kind {
            for entry in stashed_forward.iter_mut() {
                update(entry);
            }
            dedup_vec(stashed_forward);
        }
        for entry in forward.iter_mut() {
            update(entry);
        }
        dedup_deque(back);
        dedup_vec(forward);
    }

    pub fn remove_tab(
        &mut self,
        closed_id: TabId,
        next_active: Location,
    ) {
        let State::Active {
            back,
            current,
            forward,
        } = &mut self.state
        else {
            self.state = State::Active {
                back: VecDeque::new(),
                current: Current {
                    location: next_active,
                    kind: AnchorKind::Pinned,
                },
                forward: Vec::new(),
            };
            return;
        };
        back.retain(|entry| entry.tab_id != closed_id);
        forward.retain(|entry| entry.tab_id != closed_id);
        if let AnchorKind::FindRoaming { stashed_forward } = &mut current.kind {
            stashed_forward.retain(|entry| entry.tab_id != closed_id);
            dedup_vec(stashed_forward);
        }
        dedup_deque(back);
        dedup_vec(forward);
        if current.location.tab_id == closed_id {
            while back.back().is_some_and(|last| last.same_spot(&next_active)) {
                back.pop_back();
            }
            while forward
                .last()
                .is_some_and(|last| last.same_spot(&next_active))
            {
                forward.pop();
            }
            *current = Current {
                location: next_active,
                kind: AnchorKind::Pinned,
            };
        }
    }

    pub fn replace_removed_tab(
        &mut self,
        replaced_id: TabId,
        destination: Location,
    ) {
        let State::Active {
            back,
            current,
            forward,
        } = &mut self.state
        else {
            self.state = State::Active {
                back: VecDeque::new(),
                current: Current {
                    location: destination,
                    kind: AnchorKind::Pinned,
                },
                forward: Vec::new(),
            };
            return;
        };
        back.retain(|entry| entry.tab_id != replaced_id);
        dedup_deque(back);
        while back.back().is_some_and(|last| last.same_spot(&destination)) {
            back.pop_back();
        }
        forward.clear();
        *current = Current {
            location: destination,
            kind: AnchorKind::Pinned,
        };
    }
}

fn rollback_find_roam(
    back: &mut VecDeque<Location>,
    current: &mut Current,
    forward: &mut Vec<Location>,
) {
    let previous = back.pop_back().expect("checked non-empty");
    let prev_kind = std::mem::replace(&mut current.kind, AnchorKind::Pinned);
    if let AnchorKind::FindRoaming { stashed_forward } = prev_kind {
        *forward = stashed_forward;
    }
    current.location = previous;
}

fn sync_origin_before_push(
    back: &mut VecDeque<Location>,
    current: &mut Current,
    origin: Location,
    line_distance: &impl Fn(usize, usize) -> usize,
) {
    if current.location.tab_id != origin.tab_id {
        let previous = current.location.clone();
        push_back(back, previous);
        *current = Current {
            location: origin,
            kind: AnchorKind::Pinned,
        };
        return;
    }
    if current.kind != AnchorKind::Pinned
        || line_distance(current.location.offset, origin.offset) < ROAM_LINE_THRESHOLD
    {
        current.location = origin;
        current.kind = AnchorKind::Pinned;
    } else {
        let previous = current.location.clone();
        push_back(back, previous);
        *current = Current {
            location: origin,
            kind: AnchorKind::Pinned,
        };
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::Direction;
    use super::HISTORY_LIMIT;
    use super::Location;
    use super::NavigationHistory;
    use super::ROAM_LINE_THRESHOLD;
    use super::adjust_offset;
    use crate::tabs::TabId;

    fn loc(
        tab: u64,
        offset: usize,
    ) -> Location {
        Location {
            tab_id: TabId::for_test(tab),
            path: Some(PathBuf::from(format!("file{tab}.md"))),
            offset,
        }
    }

    // Pretend each line is 10 bytes wide for pure unit tests.
    fn line_dist(
        a: usize,
        b: usize,
    ) -> usize {
        (a / 10).abs_diff(b / 10)
    }

    #[test]
    fn jump_back_and_forward_round_trips_and_new_jump_clears_forward() {
        let mut h = NavigationHistory::with_initial(loc(1, 0));
        assert_eq!(h.peek(Direction::Back), None);
        assert_eq!(h.peek(Direction::Forward), None);

        h.record_jump(loc(1, 0), loc(1, 100), line_dist);
        h.record_jump(loc(1, 100), loc(2, 40), line_dist);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 100)));
        assert_eq!(h.peek(Direction::Forward), None);

        // Step back from (2, 40) to (1, 100).
        let target = h.peek(Direction::Back).unwrap().clone();
        h.commit_step(Direction::Back, loc(2, 40), target);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 0)));
        assert_eq!(h.peek(Direction::Forward), Some(&loc(2, 40)));

        // Step back again to (1, 0).
        let target = h.peek(Direction::Back).unwrap().clone();
        h.commit_step(Direction::Back, loc(1, 100), target);
        assert_eq!(h.peek(Direction::Back), None);
        assert_eq!(h.peek(Direction::Forward), Some(&loc(1, 100)));

        // Step forward to (1, 100).
        let target = h.peek(Direction::Forward).unwrap().clone();
        h.commit_step(Direction::Forward, loc(1, 0), target);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 0)));
        assert_eq!(h.peek(Direction::Forward), Some(&loc(2, 40)));

        // New jump from (1, 100) to (1, 300) clears forward stack.
        h.record_jump(loc(1, 100), loc(1, 300), line_dist);
        assert_eq!(h.peek(Direction::Forward), None);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 100)));
    }

    #[test]
    fn sequential_motion_collapses_into_one_roam_and_pins_on_edit() {
        let mut h = NavigationHistory::with_initial(loc(1, 0));

        // Moves below ROAM_LINE_THRESHOLD stay anchored at 0.
        for line in 1..ROAM_LINE_THRESHOLD {
            h.record_motion(loc(1, line * 10), line_dist);
            assert_eq!(h.peek(Direction::Back), None);
        }

        // Crossing the threshold records 0 once and roams through line 20.
        for line in ROAM_LINE_THRESHOLD..=20 {
            h.record_motion(loc(1, line * 10), line_dist);
            assert_eq!(h.peek(Direction::Back), Some(&loc(1, 0)));
        }

        // Editing at line 20 pins line 20; further motion past threshold now
        // pushes line 20 onto back.
        h.record_edit(loc(1, 200), line_dist);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 0)));

        h.record_motion(loc(1, (20 + ROAM_LINE_THRESHOLD) * 10), line_dist);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 200)));
    }

    #[test]
    fn local_edit_after_back_preserves_forward_and_adjusts_offsets() {
        let mut h = NavigationHistory::with_initial(loc(1, 0));
        h.record_jump(loc(1, 0), loc(1, 100), line_dist);

        // Go back to 0.
        let target = h.peek(Direction::Back).unwrap().clone();
        h.commit_step(Direction::Back, loc(1, 100), target);
        assert_eq!(h.peek(Direction::Forward), Some(&loc(1, 100)));

        // Insert 12 bytes at offset 0 (same line): forward shifts 100 -> 112
        // and stays intact.
        h.adjust_after_edit(TabId::for_test(1), &(0..0), 12);
        h.record_edit(loc(1, 12), line_dist);
        assert_eq!(h.peek(Direction::Forward), Some(&loc(1, 112)));

        // Go forward to 112; back now points to the edited spot 12.
        let target = h.peek(Direction::Forward).unwrap().clone();
        h.commit_step(Direction::Forward, loc(1, 12), target);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 12)));
    }

    #[test]
    fn incremental_roam_collapses_on_restore_origin() {
        let mut h = NavigationHistory::with_initial(loc(1, 10));
        h.record_jump(loc(1, 10), loc(1, 200), line_dist);
        let back_target = h.peek(Direction::Back).unwrap().clone();
        h.commit_step(Direction::Back, loc(1, 200), back_target);
        assert_eq!(h.peek(Direction::Forward), Some(&loc(1, 200)));

        h.record_find_preview(loc(1, 10), loc(1, 50), line_dist);
        h.record_find_preview(loc(1, 50), loc(1, 90), line_dist);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 10)));
        assert_eq!(h.peek(Direction::Forward), None);

        h.restore_find_roam(loc(1, 10));
        assert_eq!(h.peek(Direction::Back), None);
        assert_eq!(h.peek(Direction::Forward), Some(&loc(1, 200)));
    }

    #[test]
    fn find_preview_started_during_motion_roaming_preserves_roamed_origin() {
        let mut h = NavigationHistory::with_initial(loc(1, 0));
        h.record_motion(loc(1, 80), line_dist);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 0)));

        // Starting Find at 80 preserves 80 on back instead of overwriting it.
        h.record_find_preview(loc(1, 80), loc(1, 200), line_dist);
        h.record_find_preview(loc(1, 200), loc(1, 240), line_dist);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 80)));

        // Stepping back returns to 80 first, then 0.
        let prev = h.peek(Direction::Back).unwrap().clone();
        h.commit_step(Direction::Back, loc(1, 240), prev);
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 0)));
    }

    #[test]
    fn remove_tab_prunes_closed_entries_and_deduplicates_neighbors() {
        let mut h = NavigationHistory::with_initial(loc(1, 10));
        h.record_jump(loc(1, 10), loc(2, 20), line_dist);
        h.record_jump(loc(2, 20), loc(1, 30), line_dist);
        h.record_jump(loc(1, 30), loc(2, 40), line_dist);

        // Closing tab 2 while active returns to tab 1 at offset 30.
        h.remove_tab(TabId::for_test(2), loc(1, 30));
        assert_eq!(h.peek(Direction::Back), Some(&loc(1, 10)));
        assert_eq!(h.peek(Direction::Forward), None);
    }

    #[test]
    fn history_caps_back_stack_at_limit() {
        let mut h = NavigationHistory::with_initial(loc(1, 0));
        for i in 1..=(HISTORY_LIMIT + 25) {
            h.record_jump(loc(1, (i - 1) * 10), loc(1, i * 10), line_dist);
        }
        let mut steps = 0;
        let mut current = loc(1, (HISTORY_LIMIT + 25) * 10);
        while let Some(prev) = h.peek(Direction::Back).cloned() {
            h.commit_step(Direction::Back, current, prev.clone());
            current = prev;
            steps += 1;
        }
        assert_eq!(steps, HISTORY_LIMIT);
        assert_eq!(current.offset, 25 * 10);
    }

    #[test]
    fn adjust_offset_handles_before_inside_and_after_ranges() {
        assert_eq!(adjust_offset(3, &(5..10), 2), 3);
        assert_eq!(adjust_offset(5, &(5..10), 2), 5);
        assert_eq!(adjust_offset(8, &(5..10), 2), 5);
        assert_eq!(adjust_offset(10, &(5..10), 2), 7);
        assert_eq!(adjust_offset(15, &(5..10), 2), 12);
        // Insertion right at offset shifts right so the mark stays on its text.
        assert_eq!(adjust_offset(5, &(5..5), 4), 9);
    }
}
