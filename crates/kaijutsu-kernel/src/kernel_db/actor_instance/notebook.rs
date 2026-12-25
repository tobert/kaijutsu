//! Actor boards share the existing topic documents. Ownership is exclusive:
//! no character or context can attach an actor's board. A post records which
//! actor and source context wrote it independently of the board's owner.

use super::*;
use crate::invocation::Invocation;

pub(crate) const NOTEBOOK_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS actor_board_owners (
    board_id BLOB NOT NULL PRIMARY KEY REFERENCES boards(board_id),
    instance_id BLOB NOT NULL CHECK (length(instance_id) = 16),
    slug TEXT NOT NULL CHECK (length(slug) > 0),
    UNIQUE (instance_id, slug)
);
CREATE TABLE IF NOT EXISTS actor_post_authors (
    block_key TEXT NOT NULL PRIMARY KEY,
    board_id BLOB NOT NULL REFERENCES actor_board_owners(board_id),
    instance_id BLOB NOT NULL CHECK (length(instance_id) = 16),
    context_id BLOB NOT NULL REFERENCES actor_memberships(context_id)
);
CREATE TRIGGER IF NOT EXISTS actor_topics_retained
BEFORE DELETE ON board_topics
WHEN EXISTS (SELECT 1 FROM actor_board_owners WHERE board_id = OLD.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board topics retain their history'); END;
CREATE TRIGGER IF NOT EXISTS actor_board_owner_not_character
BEFORE INSERT ON actor_board_owners
WHEN EXISTS (SELECT 1 FROM boards WHERE board_id = NEW.board_id AND owner_character IS NOT NULL)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be character-owned'); END;
CREATE TRIGGER IF NOT EXISTS actor_board_owner_not_context
BEFORE INSERT ON actor_board_owners
WHEN EXISTS (SELECT 1 FROM contexts WHERE board_id = NEW.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be attached to a context'); END;
CREATE TRIGGER IF NOT EXISTS actor_board_owner_no_character_update
BEFORE UPDATE OF owner_character ON boards
WHEN NEW.owner_character IS NOT NULL
  AND EXISTS (SELECT 1 FROM actor_board_owners WHERE board_id = NEW.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be character-owned'); END;
CREATE TRIGGER IF NOT EXISTS actor_board_owner_no_context_insert
BEFORE INSERT ON contexts
WHEN NEW.board_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM actor_board_owners WHERE board_id = NEW.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be attached to a context'); END;
CREATE TRIGGER IF NOT EXISTS actor_board_owner_no_context_update
BEFORE UPDATE OF board_id ON contexts
WHEN NEW.board_id IS NOT NULL
  AND EXISTS (SELECT 1 FROM actor_board_owners WHERE board_id = NEW.board_id)
BEGIN SELECT RAISE(ABORT, 'actor board cannot be attached to a context'); END;
CREATE TRIGGER IF NOT EXISTS actor_board_owners_immutable_update
BEFORE UPDATE ON actor_board_owners
BEGIN SELECT RAISE(ABORT, 'actor board owners are immutable'); END;
CREATE TRIGGER IF NOT EXISTS actor_board_owners_immutable_delete
BEFORE DELETE ON actor_board_owners
BEGIN SELECT RAISE(ABORT, 'actor board owners are immutable'); END;
CREATE TRIGGER IF NOT EXISTS actor_post_authors_immutable_update
BEFORE UPDATE ON actor_post_authors
BEGIN SELECT RAISE(ABORT, 'actor post authors are immutable'); END;
CREATE TRIGGER IF NOT EXISTS actor_post_authors_immutable_delete
BEFORE DELETE ON actor_post_authors
BEGIN SELECT RAISE(ABORT, 'actor post authors are immutable'); END;
";

fn invalid(reason: impl Into<String>) -> KernelDbError { KernelDbError::Validation(reason.into()) }

impl ActorInstanceId {
    pub(crate) fn parse_hex(s: &str) -> Option<Self> {
        if s.len() != 32 { return None; }
        uuid::Uuid::try_parse(s).ok().map(Self)
    }
}

impl KernelDb {
    pub(crate) fn notebook_actor(&self, inv: &Invocation, address: &str) -> KernelDbResult<ActorInstanceId> {
        if address == "self" {
            return self.actor_issuer(inv)?.map(|(actor, _)| actor.id)
                .ok_or_else(|| invalid("use '@actor/self' from the actor's current turn"));
        }
        // Stored links use IDs, including dormant and retired owners. A name
        // is a convenience for looking up a live actor, never a stored route.
        if address.len() == 32 && address.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Some(id) = ActorInstanceId::parse_hex(address)
                && self.conn.query_row("SELECT EXISTS(SELECT 1 FROM actor_memberships WHERE instance_id = ?1)",
                    [blob_param(id.0.as_bytes())], |r| r.get::<_, bool>(0))?
            {
                return Ok(id);
            }
        } else if let Some(row) = self.find_context_by_label(address)?
            && let Some(actor) = self.actor_instance(row.context_id)?
        {
            return Ok(actor.id);
        }
        Err(invalid(format!("no actor '{address}'; use its full actor ID")))
    }

    pub(crate) fn actor_topic_board(&self, document: ContextId) -> KernelDbResult<Option<BoardId>> {
        Ok(self.conn.query_row(
            "SELECT t.board_id FROM board_topics t JOIN actor_board_owners a USING (board_id) WHERE t.document_id = ?1",
            [blob_param(document.as_bytes())], |r| read_board_id(r, 0),
        ).optional()?)
    }

    pub(crate) fn actor_board_owner(&self, board: BoardId) -> KernelDbResult<Option<(ActorInstanceId, String)>> {
        Ok(self.conn.query_row(
            "SELECT instance_id, slug FROM actor_board_owners WHERE board_id = ?1",
            [blob_param(board.as_bytes())], |r| Ok((ActorInstanceId(uuid::Uuid::from_bytes(r.get(0)?)), r.get(1)?)),
        ).optional()?)
    }

    pub(crate) fn actor_board(&self, id: ActorInstanceId, slug: &str) -> KernelDbResult<Option<BoardRow>> {
        let board = self.conn.query_row(
            "SELECT board_id FROM actor_board_owners WHERE instance_id = ?1 AND slug = ?2",
            params![blob_param(id.0.as_bytes()), slug], |r| read_board_id(r, 0),
        ).optional()?;
        match board {
            Some(board) => self.get_board(board),
            None => Ok(None),
        }
    }

    pub(crate) fn actor_boards(&self, owner: Option<ActorInstanceId>) -> KernelDbResult<Vec<(ActorInstanceId, String, BoardRow)>> {
        let mut stmt = self.conn.prepare(
            "SELECT instance_id, slug, board_id FROM actor_board_owners
             WHERE (?1 IS NULL OR instance_id = ?1) ORDER BY instance_id, slug",
        )?;
        let rows = stmt.query_map([owner.map(|id| id.0.into_bytes())], |r| {
            Ok((ActorInstanceId(uuid::Uuid::from_bytes(r.get(0)?)), r.get(1)?, read_board_id(r, 2)?))
        })?;
        let mut boards = Vec::new();
        for row in rows {
            let (id, slug, board_id) = row?;
            let board = self.get_board(board_id)?.ok_or_else(|| KernelDbError::Corrupt(format!("missing actor board {}", board_id.short())))?;
            boards.push((id, slug, board));
        }
        Ok(boards)
    }

    pub(crate) fn create_actor_board(&self, inv: &Invocation, slug: &str, desc: &str, lazy: bool) -> KernelDbResult<BoardRow> {
        if self.conn.is_autocommit() {
            return self.in_transaction(|db| db.create_actor_board(inv, slug, desc, lazy));
        }
        if slug.is_empty() || (lazy && slug != "work") {
            return Err(invalid("only the default 'work' board can be created on first use"));
        }
        let (issuer, _) = self.actor_issuer(inv)?.ok_or_else(|| invalid("create an actor board from the owner's current turn"))?;
        if let Some(board) = self.actor_board(issuer.id, slug)? {
            if lazy { return Ok(board); }
            return Err(KernelDbError::LabelConflict(format!("actor board '{slug}' already exists")));
        }
        let board = BoardRow {
            board_id: BoardId::new(), owner_character: None, slug: None, description: desc.into(),
            write_policy: BoardWritePolicy::Open, created_by: inv.actor_id, created_at: now_millis(), archived_at: None,
        };
        self.insert_board(&board)?;
        self.conn.execute(
            "INSERT INTO actor_board_owners (board_id, instance_id, slug) VALUES (?1, ?2, ?3)",
            params![blob_param(board.board_id.as_bytes()), blob_param(issuer.id.0.as_bytes()), slug],
        )?;
        Ok(board)
    }

    /// `None` means the ordinary character or context rules apply. An actor
    /// owner never falls through to those rules, even for a shared character.
    pub(crate) fn require_actor_board_writer(&self, board: BoardId, inv: &Invocation) -> KernelDbResult<Option<ActorInstanceId>> {
        let Some((owner, _)) = self.actor_board_owner(board)? else { return Ok(None) };
        let (issuer, _) = self.actor_issuer(inv)?.ok_or_else(|| invalid("write from the board owner's current turn"))?;
        if issuer.id != owner { return Err(invalid(format!("only actor {} can write on this board", owner.to_hex()))); }
        Ok(Some(issuer.id))
    }

    pub(crate) fn record_actor_post(&self, board: BoardId, inv: &Invocation, block: BlockId) -> KernelDbResult<()> {
        if self.conn.is_autocommit() || block.principal_id != inv.actor_id {
            return Err(invalid("actor attribution does not match the post transaction"));
        }
        let author = self.require_actor_board_writer(board, inv)?.ok_or_else(|| invalid("this is not an actor board"))?;
        let source = inv.context_id.ok_or_else(|| invalid("missing actor context"))?;
        if self.conn.execute(
            "INSERT INTO actor_post_authors (block_key, board_id, instance_id, context_id)
             SELECT ?1, board_id, ?3, ?4 FROM board_topics WHERE board_id = ?2 AND document_id = ?5",
            params![block.to_key(), blob_param(board.as_bytes()), blob_param(author.0.as_bytes()),
                blob_param(source.as_bytes()), blob_param(block.context_id.as_bytes())],
        )? != 1 {
            return Err(invalid("the post does not belong to this board"));
        }
        Ok(())
    }

    pub(crate) fn actor_post_author(&self, block: BlockId) -> KernelDbResult<Option<ActorInstanceId>> {
        Ok(self.conn.query_row(
            "SELECT instance_id FROM actor_post_authors WHERE block_key = ?1", [block.to_key()],
            |r| Ok(ActorInstanceId(uuid::Uuid::from_bytes(r.get(0)?))),
        ).optional()?)
    }
}
