-- Parking and retry for the milestone queue (#3497, part 4 of #3146).
-- `parked_from` is the lane that parked the item: 'run' (its ticket run failed, was cancelled
-- or never got an approved review), 'merge' (verify-and-merge refused, a sign-off is needed or
-- the worktree is gone) or 'dependency' (an item it waits on is parked). `parked_on` is the
-- parked item a 'dependency' park waits on (the root of the cascade); removing that item
-- clears it. `resume_from_step` is set by `queue retry --from-step` and cleared once the
-- runner sees the resumed run live: the runner resumes the item's run instead of starting a
-- new one.
ALTER TABLE queue_items ADD COLUMN parked_from TEXT CHECK (parked_from IN ('run', 'merge', 'dependency'));
ALTER TABLE queue_items ADD COLUMN parked_on TEXT REFERENCES queue_items(id) ON DELETE SET NULL;
ALTER TABLE queue_items ADD COLUMN resume_from_step TEXT;
