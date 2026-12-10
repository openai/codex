-- A revision identifies the saved items in one physical rollout. Its byte offset
-- must match the projection checkpoint, which older writers can advance alone.
ALTER TABLE thread_history_projection_state ADD COLUMN items_revision TEXT;
ALTER TABLE thread_history_projection_state ADD COLUMN items_revision_byte_offset INTEGER;

UPDATE thread_history_projection_state
SET items_revision = hex(randomblob(16)),
    items_revision_byte_offset = next_rollout_byte_offset;
