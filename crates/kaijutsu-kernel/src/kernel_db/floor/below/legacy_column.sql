-- A context that still carries its type.
ALTER TABLE contexts ADD COLUMN context_type TEXT NOT NULL DEFAULT 'default';
