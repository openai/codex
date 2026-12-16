-- Return unused image pages to the filesystem when their last owner is deleted.
PRAGMA auto_vacuum = FULL;

CREATE TABLE IF NOT EXISTS images (
    digest TEXT PRIMARY KEY NOT NULL,
    bytes BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS image_owners (
    thread_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES images(digest),
    PRIMARY KEY (thread_id, session_id, digest)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS image_owners_by_digest ON image_owners(digest);

CREATE TRIGGER IF NOT EXISTS delete_unowned_image AFTER DELETE ON image_owners
WHEN NOT EXISTS (SELECT 1 FROM image_owners WHERE digest = OLD.digest)
BEGIN
    DELETE FROM images WHERE digest = OLD.digest;
END;
