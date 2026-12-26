-- Tracks from before beat periods were kept in nanoseconds.
ALTER TABLE tracks DROP COLUMN period_ns;
