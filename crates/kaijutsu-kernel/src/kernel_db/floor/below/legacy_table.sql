-- Casts that never moved into character slots.
CREATE TABLE casts (cast_id BLOB NOT NULL PRIMARY KEY, label TEXT NOT NULL UNIQUE);
INSERT INTO casts VALUES (zeroblob(16), 'ensemble');
