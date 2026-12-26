-- For the first hours a turn could be given a reading of its checkout taken
-- before the last turn there ended, so its start or end lacked those edits.
-- Those files are dropped from the record: a wrong start is worse than none.
-- The indexes come first; "when did a turn last end here" is also asked on
-- every turn (last_change in api/turn_capture.rs).
CREATE INDEX IF NOT EXISTS idx_turn_captures_repo_ended ON turn_captures (repo_root, ended_at);
CREATE INDEX IF NOT EXISTS idx_turn_captures_worker_ended ON turn_captures (worker, ended_at);
UPDATE turn_captures SET world='', world_state='too_soon', world_at=NULL
 WHERE world<>'' AND EXISTS (SELECT 1 FROM turn_captures p WHERE p.repo_root=turn_captures.repo_root
   AND p.ended_at>turn_captures.world_at AND p.ended_at<=turn_captures.started_at AND p.id<>turn_captures.id);
UPDATE turn_captures SET world='', world_state='too_soon', world_at=NULL
 WHERE world<>'' AND EXISTS (SELECT 1 FROM turn_captures p WHERE p.worker=turn_captures.worker
   AND p.ended_at>turn_captures.world_at AND p.ended_at<=turn_captures.started_at AND p.id<>turn_captures.id);
UPDATE turn_captures SET end_world='', end_world_at=NULL WHERE end_world<>'' AND end_world_at<ended_at;
