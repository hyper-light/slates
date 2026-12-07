//! The holder's side of the content plane (§4.10 "Content replication", §4.8 mechanism 1): one content
//! request answered on the shard that keeps this node's hold. Authority for the object comes first
//! (AUD-29-45), then the retention rule at the door (`crate::content_retention::admits`), the verified hold,
//! and the retention rule over what a held put superseded (AUD-29-43). The fleet's record session and the
//! daemon's test hook both serve through [`serve`], so a test drives the production path with only the
//! authority decision replaced. An acknowledgement is answered only once the shard's recovery image carrying
//! the put is committed into anchor-owned RAM (AUD-29-59), so a warm restart keeps every acknowledged
//! replica.

use std::collections::BTreeMap;

use slates_cluster::content::ContentAccess;
use slates_db::register::{
  Acceptor, HostId, ObjectId, PersistedAcceptor, RegionId, RegionalConfiguration, RootConfiguration,
};
use slates_wire::Wire;

use crate::state::ShardState;

/// The shard memory a content hold borrows for one operation (AUD-29-43): the shard store's chunk arena, its
/// byte budget and its metadata ledger.
pub(crate) fn hold_space(
  store: &mut slates_vfs::volume::Store,
) -> slates_cluster::content::HoldSpace<'_> {
  slates_cluster::content::HoldSpace {
    arena: store.content.arena_mut(),
    budget: &mut store.budget,
    metadata: &mut store.metadata,
  }
}

/// What a holder knows of the regions, for a put from the owner of an object homed in another region
/// (`docs/wip/mirroring.md` decision 2): the root configuration, each region's declared mirror, every member's
/// region, and the holder's own.
pub(crate) struct MirrorView<'a> {
  /// The root group's committed configuration: homes moved and regions promoted.
  pub(crate) root: &'a RootConfiguration,
  /// Each region's declared mirror (the manifest's `mirrors`).
  pub(crate) mirrors: &'a BTreeMap<RegionId, RegionId>,
  /// Every member's declared region.
  pub(crate) regions: &'a BTreeMap<HostId, RegionId>,
  /// This holder's region.
  pub(crate) own: RegionId,
}

impl MirrorView<'_> {
  /// Whether `peer` may place `object`'s content here as a mirror copy (`slates_db::mirror::admits_mirror_put`):
  /// only a placement, only at the home's declared mirror, only from a member of the object's standing home.
  pub(crate) fn admits_put(&self, peer: HostId, access: ContentAccess, object: ObjectId) -> bool {
    access == ContentAccess::Place
      && slates_db::mirror::admits_mirror_put(
        self.root,
        self.mirrors,
        self.regions,
        self.own,
        peer,
        object,
      )
      .is_ok()
  }
}

/// Serves one content request as `local`, with `authorized` deciding the access asked for the object named
/// from the committed configuration and this holder's records. Returns the reply: an empty one for
/// anything refused, malformed, unverifiable or unheld.
pub(crate) fn serve(
  state: &mut ShardState,
  local: HostId,
  request: &[u8],
  authorized: impl FnOnce(
    &RegionalConfiguration,
    &BTreeMap<ObjectId, Acceptor>,
    &MirrorView<'_>,
    ContentAccess,
    ObjectId,
  ) -> bool,
) -> Vec<u8> {
  let (council, records) = (&state.council, state.holder_records.as_map());
  let mirror = MirrorView {
    root: state.root.configuration(),
    mirrors: &state.region_mirrors,
    regions: &state.node_regions,
    own: state
      .node_regions
      .get(&local)
      .copied()
      .unwrap_or(RegionId(0)),
  };
  let unauthorized_before = state.held_content.unauthorized();
  let (reply, held) = state.held_content.serve(
    &mut hold_space(&mut state.store),
    local,
    request,
    |access, object| authorized(council.configuration(), records, &mirror, access, object),
    |object, sequence, manifest| {
      crate::content_retention::admits(records, local, object, sequence, manifest)
    },
  );
  // A request the access rule refused is counted (the hold answers it with the same empty reply as anything unheld,
  // so without the count a refused placement, a mirror's among them, was invisible).
  let refused = state
    .held_content
    .unauthorized()
    .saturating_sub(unauthorized_before);
  if refused > 0 {
    let count = state.refusals.entry(CONTENT_UNAUTHORIZED).or_insert(0);
    *count = count.saturating_add(refused);
  } else {
    let kind = if reply.is_empty() {
      CONTENT_ANSWERED_EMPTY
    } else {
      CONTENT_ANSWERED
    };
    let count = state.refusals.entry(kind).or_insert(0);
    *count = count.saturating_add(1);
  }
  let Some(object) = held else {
    return reply;
  };
  // A newer placement supersedes an older one still ahead of the records (AUD-29-43).
  crate::content_retention::retain_object(state, object);
  // The acknowledgement stands behind the shard's publish (AUD-29-59, §4.8 persistence before reply): only
  // content a committed image carries is acknowledged. A refused publish answers no acknowledgement; the
  // content stays held, charged, and rides the next publish that commits.
  if crate::verbs::publish_shard(state).is_err() {
    let count = state.refusals.entry(CONTENT_UNPUBLISHED).or_insert(0);
    *count = count.saturating_add(1);
    return Vec::new();
  }
  reply
}

/// The status count of content requests this holder's access rule refused (a placement from a peer that may not
/// place the object here, a read of an object the peer may not read).
pub(crate) const CONTENT_UNAUTHORIZED: &str = "fleet.content.unauthorized";

/// The status count of content requests this holder answered (an offer's missing set or acknowledgement, a chunk's
/// progress, a fetch's archive or piece).
pub(crate) const CONTENT_ANSWERED: &str = "fleet.content.answered";

/// The status count of content requests the access rule allowed but this holder answered empty: malformed,
/// unverifiable, past its capacity, refused by its retention rule, unstaged or unheld.
pub(crate) const CONTENT_ANSWERED_EMPTY: &str = "fleet.content.answered_empty";

/// The status count under which a holder records a put it held but could not publish into its shard's
/// recovery image, and so did not acknowledge (AUD-29-59).
/// Format: a refusal name in the daemon's status report, alongside the verbs' refusal kinds.
pub(crate) const CONTENT_UNPUBLISHED: &str = "fleet.content.unpublished";

/// One held register as a recovery image keeps it (§4.8 "persistence before reply"): its object and the acceptor's
/// durable state in the acceptor's one encoding (`PersistedAcceptor`: the owner and configuration generation it serves
/// under, the epoch its fence has seen, and the retired owner an install last moved its authority from, A-251). The
/// register's head piece carries it with no position, and each accepted position is a piece of its own
/// ([`HeldPosition`], A-367); recovery puts them back together.
#[derive(Clone, Debug, PartialEq, Eq, Wire)]
struct HeldRegister {
  object: [u8; 16],
  acceptor: PersistedAcceptor,
}

/// One accepted position of a held register as its own piece (A-367), keyed by its object and sequence: the epoch it was
/// accepted at and the record's bytes. A holder's publication carries the positions it accepted since its last one, so
/// an acknowledgement costs its record, never the ledger the holder already carries; before, the register was one piece,
/// and every version of a green re-published every version its holders kept.
#[derive(Clone, Debug, PartialEq, Eq, Wire)]
struct HeldPosition {
  epoch: u64,
  value: Vec<u8>,
}

/// Format: the kind byte of a held piece's key (A-270; `slates_vfs::recover::HeldPiece`): the mirror records, one held
/// register's head, one live copy's head, one live copy's entry, one live log this shard ships as its owner (A-344), one
/// held register's accepted position (A-367), and one stored chunk, one held manifest and one stage of the content hold
/// (A-376). Key order is kind, then object, then position. Kind 0, the content hold's whole image before layout 30, is
/// cut no more.
const KIND_MIRRORED: u8 = 1;
/// Format: see [`KIND_MIRRORED`].
const KIND_REGISTER: u8 = 2;
/// Format: see [`KIND_MIRRORED`].
const KIND_LIVE_HEAD: u8 = 3;
/// Format: see [`KIND_MIRRORED`].
const KIND_LIVE_ENTRY: u8 = 4;
/// Format: see [`KIND_MIRRORED`]; its bytes are a `live_ship::OwnedLive` (A-344).
const KIND_LIVE_OWNED: u8 = 5;
/// Format: see [`KIND_MIRRORED`]; its bytes are a [`HeldPosition`], its key's position the position's sequence (A-367).
const KIND_REGISTER_POSITION: u8 = 6;
/// Format: see [`KIND_MIRRORED`]; a stored chunk of the content hold (A-376), keyed by its identity's first 24 bytes (a
/// BLAKE3 output's prefix: a collision is a 2^96 search), its bytes the chunk's image (`ContentHold::piece_bytes`).
const KIND_CONTENT_CHUNK: u8 = 7;
/// Format: see [`KIND_MIRRORED`]; a manifest held for an object (A-376), keyed by the first 24 bytes of the BLAKE3 of its
/// object and identity (one manifest may be held for several objects), its bytes its identity and image.
const KIND_CONTENT_MANIFEST: u8 = 8;
/// Format: see [`KIND_MIRRORED`]; an object's stage of the content hold (A-376), keyed by its object, its bytes its image.
const KIND_CONTENT_STAGE: u8 = 9;
/// Format: the piece kind of a holder's durable checkpoint of a green's replica (A-404), keyed by the green.
const KIND_REPLICA_CHECKPOINT: u8 = 10;

/// Format: the piece kind of a repository window kept as a chunk of the shard's chunk store (A-727 slice a3), keyed by
/// its handle (`vcs_store::arena_windows`).
const KIND_VCS_WINDOW: u8 = 11;

/// Format: the piece kind of a list of the shard's repository content store (A-727 slice a3b), keyed by its identity's
/// first 24 bytes; its bytes the identity, then the list's.
const KIND_VCS_LIST: u8 = 12;

/// Format: the piece kind of an object's name in the shard's repository content store (A-727 slice a3b; the identity
/// rule), keyed by the identity's first 24 bytes; its bytes the identity (BLAKE3 of the object), then the root.
const KIND_VCS_NAME: u8 = 13;

/// Format: the retired piece kind of a region hold without its owners (A-724 piece 8c, before A-727 (d1a)): refused typed
/// at a restore ([`HeldRefused::Retired`]), never read as a hold of no owner (main 01a20182's ruling of 2026-11-23).
const KIND_VCS_REGION_HOLD_RETIRED: u8 = 14;

/// Format: the piece kind of a region hold of the shard's repository content store and its owners (A-724 piece 8c: a
/// home's holds for the region survive its restart; A-727 (d1a): each names who it is for), keyed by the identity's
/// first 24 bytes; its bytes the identity, then each owner (`slates_cluster::homes::HomeOwner::encode_into`), at least
/// one.
const KIND_VCS_REGION_HOLD: u8 = 20;

/// Format: the piece kind of a window let go before A-923, with no let-go number (A-767 C1 step 2b): its bytes the
/// identity, then its length (`u64`, little-endian). Read at a restore alone and never written (main's ruling of
/// 2026-11-25, a migration): each is taken back as let go, numbered after the image's numbered aways
/// (`ContentStore::restore_away_renumbered`), and the next publication writes it in [`KIND_VCS_AWAY`]'s form. Refused,
/// a text brought back by its bytes would be lost (a Mercurial named file's read). Its reader goes once every daemon
/// has published since A-923: images live in RAM alone, so none can carry the kind then (A-923).
/// Format: a kind byte of the shard image's entries, retired.
const KIND_VCS_AWAY_RETIRED: u8 = 15;

#[cfg(test)]
std::thread_local! {
  /// Test support (A-923's restart red): the shard's Aways family written as an image before A-923 wrote it, each entry
  /// of the retired kind and form ([`KIND_VCS_AWAY_RETIRED`]: the identity, then the length, no let-go number).
  pub(crate) static AWAYS_BEFORE_A923: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Format: the piece kind of a window let go of the shard's repository content store (A-767 C1 step 2b, main's ruling
/// (a) of 2026-11-22 02:52: the image records it, so a restart keeps it let go, never absent; A-923: at its let-go
/// number, the Aways family's coordinate), keyed by the identity's first 24 bytes; its bytes the identity, then its
/// length and its let-go number (each `u64`, little-endian).
const KIND_VCS_AWAY: u8 = 21;

/// Format: the piece kind of a home's record of where a window a landed pack carried lies on the node's store (goal 93
/// item 2b(b), `vcs_store::homes::LandedAt`), keyed by the window identity's first 24 bytes; its bytes the identity,
/// then the record's (the pack's identity, its length and the window's offset).
const KIND_VCS_LANDED_AT: u8 = 16;

/// Format: the piece kind of a home's record of the Mercurial file revision a window it let go once landed holds (goal
/// 93 item 2b(b), `vcs_store::homes::HgLanded`), keyed by the window identity's first 24 bytes; its bytes the identity,
/// then the record's (the repository, the node, the path).
const KIND_VCS_LANDED_HG: u8 = 17;

/// Format: the piece kind of a page of one of the repository content store's or homes' paged families (A-870 piece 1,
/// `crate::image_pages`): keyed by its family's byte and its depth, then its first coordinate; its bytes its entries,
/// each as the piece of its own kind it would be alone (windows, lists, names, windows let go, region holds, landed
/// records), which a restore expands and reads as before.
const KIND_VCS_PAGE: u8 = 18;

/// Format: the piece kind of a part of a repository's state log this shard owes some candidate as the log's owner
/// (A-921's second mode, main 01a20182's ruling of 2026-11-26; `state_log::StateLogs`), keyed by the log's register and
/// the part's position; its bytes the part's register value. A warm start owes each again to every candidate.
const KIND_OWED_PART: u8 = 22;

/// Format: the piece kind of a state log's committed floor this shard keeps as the log's owner (A-919 (C),
/// `state_log::StateLogs::floor`), keyed by the log's register at slot 0; its bytes the floor's position (u64 LE) and
/// the chain's digest through it ([`FLOOR_PIECE_BYTES`]).
const KIND_LOG_FLOOR: u8 = 23;

/// Format: a floor piece's bytes: its position (u64 LE), then the chain's digest.
const FLOOR_PIECE_BYTES: usize = size_of::<u64>() + slates_db::register::DIGEST_BYTES;

/// The key of `family`'s `page`.
fn page_key(family: crate::image_pages::Family, page: crate::image_pages::Page) -> PieceKey {
  let object: [u8; 16] = core::array::from_fn(|at| match at {
    0 => family.byte(),
    1 => page.depth,
    _ => 0,
  });
  piece_key(KIND_VCS_PAGE, object, page.start)
}

/// The family and page a page piece's key names, none for a key of another kind or of no family.
fn page_of_key(key: &PieceKey) -> Option<(crate::image_pages::Family, crate::image_pages::Page)> {
  let (kind, object, start) = split_key(key);
  (kind == KIND_VCS_PAGE).then_some(())?;
  let family = crate::image_pages::Family::of_byte(*object.first()?)?;
  let depth = *object.get(1)?;
  Some((family, crate::image_pages::Page { depth, start }))
}

/// The paged family whose page a piece's key names, none for a piece of no page (A-870 piece 1): what a test sorts a
/// delta's pieces by.
#[cfg(test)]
pub(crate) fn page_family(key: &PieceKey) -> Option<crate::image_pages::Family> {
  page_of_key(key).map(|(family, _)| family)
}

/// Whether a piece of `kind` is an entry of a paged family (A-870): what a page carries, and what an image before
/// A-870 carried one piece each.
fn is_paged_entry_kind(kind: u8) -> bool {
  matches!(
    kind,
    KIND_VCS_WINDOW
      | KIND_VCS_LIST
      | KIND_VCS_NAME
      | KIND_VCS_REGION_HOLD
      | KIND_VCS_AWAY
      | KIND_VCS_AWAY_RETIRED
      | KIND_VCS_LANDED_AT
      | KIND_VCS_LANDED_HG
  )
}

/// A content identity's coordinate in a paged family: its first eight bytes, big-endian, so coordinate order is identity
/// order.
fn coordinate_of(identity: &slates_vcs::ContentId) -> u64 {
  identity
    .0
    .first_chunk::<{ size_of::<u64>() }>()
    .map_or(0, |bytes| u64::from_be_bytes(*bytes))
}

/// The key of a repository content store's piece of `kind` for `identity`: its first 24 bytes, as a held chunk's is.
fn vcs_node_key(kind: u8, identity: &slates_vcs::ContentId) -> PieceKey {
  let object: [u8; 16] = identity.0[..16].try_into().unwrap_or_default();
  let position = identity.0[16..24].try_into().map_or(0, u64::from_be_bytes);
  piece_key(kind, object, position)
}

/// A held piece's key: what [`slates_vfs::recover::HELD_PIECE_KEY_BYTES`] says.
type PieceKey = [u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES];

/// Format: where a piece key's object id starts, after its kind byte.
const KEY_OBJECT_AT: usize = size_of::<u8>();
/// Format: where a piece key's position starts, after its object id.
const KEY_POSITION_AT: usize = KEY_OBJECT_AT + size_of::<ObjectId>();

/// The key of the piece of `kind` for `object` at `position` (big-endian, so key order within an object is position
/// order).
fn piece_key(kind: u8, object: [u8; 16], position: u64) -> PieceKey {
  let mut key = [0u8; slates_vfs::recover::HELD_PIECE_KEY_BYTES];
  for (byte, value) in key.iter_mut().zip(
    std::iter::once(kind)
      .chain(object)
      .chain(position.to_be_bytes()),
  ) {
    *byte = value;
  }
  key
}

/// The key of the content hold's `piece` (A-376): a chunk by its identity's first 24 bytes, a manifest by the first 24
/// bytes of the BLAKE3 of its object and identity, a stage by its object.
fn hold_piece_key(piece: &slates_cluster::content::HoldPiece) -> PieceKey {
  use slates_cluster::content::HoldPiece;
  let digest_key = |kind: u8, digest: &[u8; 32]| {
    let object_bytes = size_of::<ObjectId>();
    let object: [u8; 16] = digest
      .get(..object_bytes)
      .and_then(|bytes| bytes.try_into().ok())
      .unwrap_or_default();
    let position = digest
      .get(object_bytes..object_bytes.saturating_add(size_of::<u64>()))
      .and_then(|bytes| bytes.try_into().ok())
      .map_or(0, u64::from_be_bytes);
    piece_key(kind, object, position)
  };
  match piece {
    HoldPiece::Chunk(identity) => digest_key(KIND_CONTENT_CHUNK, identity),
    HoldPiece::Manifest(object, identity) => {
      let mut hasher = blake3::Hasher::new();
      hasher.update(&object.0);
      hasher.update(identity);
      digest_key(KIND_CONTENT_MANIFEST, hasher.finalize().as_bytes())
    }
    HoldPiece::Stage(object) => piece_key(KIND_CONTENT_STAGE, object.0, 0),
  }
}

/// A piece key's kind, object and position.
fn split_key(key: &PieceKey) -> (u8, [u8; 16], u64) {
  // A key always has its kind byte; `u8::MAX`, a kind no build cuts, is refused as unknown should one not.
  let kind = key.first().copied().unwrap_or(u8::MAX);
  let object = key
    .get(KEY_OBJECT_AT..KEY_POSITION_AT)
    .and_then(|bytes| bytes.try_into().ok())
    .unwrap_or_default();
  let position = key
    .get(KEY_POSITION_AT..)
    .and_then(|bytes| bytes.try_into().ok())
    .map_or(0, u64::from_be_bytes);
  (kind, object, position)
}

/// What a holder keeps for other owners, as its shard's recovery image carries it (A-270): the content it holds as a
/// piece per stored chunk, per held manifest and per stage (`ContentHold::pieces`, AUD-29-59, A-376), so a put's
/// publication carries the content it put; the mirror records, one whole piece; each register it holds as a head piece,
/// with its fence, and a piece per position it accepted (A-367), so an acknowledgement's publication carries the record
/// it acknowledged; and each copy of another owner's live log (A-200) as a head piece and a piece per entry, so a live
/// write's publication carries the entry it added. A warm restart keeps the member id, so all
/// of it must survive one: an acknowledged record a restarted holder no longer had would let its takeover promise count
/// toward `f + 1` without it (Vertical Paxos II's acceptor; Raft, Figure 2: persistent state before responding).
pub(crate) fn held_image(state: &ShardState) -> Vec<slates_vfs::recover::HeldPiece> {
  held_image_paged(state).0
}

/// [`held_image`], and whether its paged families are the shard's now (A-870 piece 2: where a change is not yet encoded
/// they are the last committed cut, [`image_committed`]): its pages copied, for a caller that keeps them (the tests, a
/// recovery's comparison); a checkpoint encodes them in place ([`held_image_unpaged`], [`paged_whole`]).
pub(crate) fn held_image_paged(state: &ShardState) -> (Vec<slates_vfs::recover::HeldPiece>, bool) {
  let mut pieces = held_image_unpaged(state);
  let (pages, carried) = paged_whole(&state.image_encoder);
  pieces.extend(
    pages
      .into_iter()
      .map(|piece| slates_vfs::recover::HeldPiece {
        key: piece.key,
        bytes: piece.bytes.to_vec(),
      }),
  );
  (pieces, carried)
}

/// Every piece the shard holds for others but its paged families' pages ([`held_image_paged`]'s, owned).
pub(crate) fn held_image_unpaged(state: &ShardState) -> Vec<slates_vfs::recover::HeldPiece> {
  let mut pieces: Vec<slates_vfs::recover::HeldPiece> = whole_pieces(state)
    .into_iter()
    .map(|(key, bytes)| slates_vfs::recover::HeldPiece { key, bytes })
    .collect();
  pieces.extend(
    state
      .held_content
      .pieces()
      .into_iter()
      .map(|(piece, bytes)| slates_vfs::recover::HeldPiece {
        key: hold_piece_key(&piece),
        bytes,
      }),
  );
  for (object, acceptor) in &state.holder_records {
    pieces.push(register_head_piece(*object, acceptor));
    pieces.extend(
      acceptor
        .positions()
        .map(|(position, sequence, epoch, value)| {
          position_piece((position, sequence), epoch, value)
        }),
    );
  }
  for (object, held) in state.live.held.iter() {
    pieces.extend(live_pieces(*object, held, 0));
  }
  // Every live log this shard ships as its owner: its epoch, its next position and its fence (A-344).
  for (volume, owned) in crate::live_ship::owned_pieces(state) {
    pieces.push(owned_piece(volume, owned));
  }
  // Every durable checkpoint of a replica this holder keeps (A-404).
  for (object, held) in &state.merge.checkpoints {
    pieces.push(checkpoint_piece(*object, held));
  }
  // Every state-log part this shard owes some candidate as the log's owner (A-921's second mode).
  pieces.extend(
    state
      .state_logs
      .parts()
      .map(|(register, position, value)| owed_part_piece(register, position, value)),
  );
  // Every state log's committed floor this shard keeps as the log's owner (A-919 (C)).
  pieces.extend(
    state
      .state_logs
      .floors()
      .map(|(register, floor)| floor_piece(register, floor)),
  );
  pieces
}

/// A state log's committed floor's piece (A-919 (C)), keyed by its register.
fn floor_piece(
  register: ObjectId,
  floor: slates_db::register::CommittedFloor,
) -> slates_vfs::recover::HeldPiece {
  let mut bytes = Vec::with_capacity(FLOOR_PIECE_BYTES);
  bytes.extend_from_slice(&floor.position.to_le_bytes());
  bytes.extend_from_slice(&floor.digest);
  slates_vfs::recover::HeldPiece {
    key: piece_key(KIND_LOG_FLOOR, register.0, 0),
    bytes,
  }
}

/// The floor a floor piece's `bytes` hold (A-919 (C)), none where they are not exactly a floor's.
fn floor_of_piece(bytes: &[u8]) -> Option<slates_db::register::CommittedFloor> {
  if bytes.len() != FLOOR_PIECE_BYTES {
    return None;
  }
  let (position, digest) = bytes.split_first_chunk::<{ size_of::<u64>() }>()?;
  Some(slates_db::register::CommittedFloor {
    position: u64::from_le_bytes(*position),
    digest: digest.try_into().ok()?,
  })
}

/// An owed state-log part's piece (A-921's second mode), keyed by its register and position.
fn owed_part_piece(
  register: ObjectId,
  position: u64,
  value: &[u8],
) -> slates_vfs::recover::HeldPiece {
  slates_vfs::recover::HeldPiece {
    key: piece_key(KIND_OWED_PART, register.0, position),
    bytes: value.to_vec(),
  }
}

/// The owed state-log parts held or let go since the last committed publication (A-921's second mode): each held now
/// put, each let go removed.
fn owed_part_changes(
  state: &ShardState,
  (put, removed): (&mut Vec<slates_vfs::recover::HeldPiece>, &mut Vec<PieceKey>),
) {
  for (register, position) in state.state_logs.changed() {
    match state.state_logs.part(register, position) {
      Some(value) => put.push(owed_part_piece(register, position, value)),
      None => removed.push(piece_key(KIND_OWED_PART, register.0, position)),
    }
  }
  // Each floor that rose since then (A-919 (C)), in the same delta as the parts let go under it.
  for (register, floor) in state.state_logs.floors_changed() {
    put.push(floor_piece(register, floor));
  }
}

/// The repository content store's and homes' entries, a page a range of each family (A-870 piece 1): its windows kept
/// as chunks (A-727 slice a3), lists, names and windows let go (a3b), region holds (A-724 piece 8c) and landed records
/// (goal 93 item 2b(b)); the encoder's, the shard's now where every change is encoded, else the last committed cut (A-870
/// piece 2); and whether they are the shard's now. Borrowed from `encoder` (goal 93, main's ruling of 2026-11-25: copied
/// into a checkpoint's every page, 11% of a 2,000-changeset push's allocations), so they live only while it is held
/// still.
pub(crate) fn paged_whole(
  encoder: &crate::image_pages::Encoder,
) -> (Vec<slates_vfs::recover::HeldPieceRef<'_>>, bool) {
  let (pages, carried) = encoder.whole();
  let pages = pages
    .into_iter()
    .map(
      |((family, page), bytes)| slates_vfs::recover::HeldPieceRef {
        key: page_key(family, page),
        bytes,
      },
    )
    .collect();
  (pages, carried)
}

/// Test support: what a delta carries, the encoder's cut's pages among its puts, copied ([`held_changes`] leaves them
/// to the encoding, borrowed, [`paged_cut`]): the delta's pieces as a reader folds them.
#[cfg(test)]
pub(crate) fn held_changes_carried(state: &ShardState) -> HeldChanges {
  let mut changes = held_changes(state);
  if changes.image_carried {
    changes
      .put
      .extend(paged_cut(&state.image_encoder).into_iter().map(|piece| {
        slates_vfs::recover::HeldPiece {
          key: piece.key,
          bytes: piece.bytes.to_vec(),
        }
      }));
  }
  changes
}

/// The pages a delta puts of the encoder's cut, where it carries it ([`HeldChanges::image_carried`]): each page
/// re-encoded since the last committed cut, borrowed from `encoder` (goal 93, main's ruling of 2026-11-25: copied into
/// the delta's pieces, 14% of a 2,000-changeset push's allocations). None where the cut is not wholly encoded.
pub(crate) fn paged_cut(
  encoder: &crate::image_pages::Encoder,
) -> Vec<slates_vfs::recover::HeldPieceRef<'_>> {
  encoder.cut().map_or_else(Vec::new, |cut| {
    cut
      .filter_map(|((family, page), bytes)| {
        bytes.map(|bytes| slates_vfs::recover::HeldPieceRef {
          key: page_key(family, page),
          bytes,
        })
      })
      .collect()
  })
}

/// The kind of the piece a landed record of the window `identity` is kept under, and its bytes: the identity, then the
/// record's (goal 93 item 2b(b)).
fn landed_kind(
  identity: &slates_vcs::ContentId,
  landed: &crate::vcs_store::homes::Landed,
) -> (u8, Vec<u8>) {
  use crate::vcs_store::homes::Landed;
  let (kind, record) = match landed {
    Landed::Pack(at) => (KIND_VCS_LANDED_AT, at.to_bytes()),
    Landed::Hg(hg) => (KIND_VCS_LANDED_HG, hg.to_bytes()),
  };
  (kind, [identity.0.as_slice(), &record].concat())
}

/// The bytes a page of a paged family holds at most before it splits in two (A-870 piece 1, `crate::image_pages`): the
/// shard's copy slice (the measured memcpy rate times a slice of the step quantum), or a test's on this shard's thread.
fn page_bytes(state: &ShardState) -> usize {
  #[cfg(test)]
  {
    let test = TEST_PAGE_BYTES.with(std::cell::Cell::get);
    if test > 0 {
      return test;
    }
  }
  usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX)
}

#[cfg(test)]
thread_local! {
  /// A test's page size for the paged families on this shard's thread, in place of [`page_bytes`]'s where more than none.
  pub(crate) static TEST_PAGE_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `family`'s entries whose coordinates lie in `lo..=hi` at the cut in flight, in coordinate order, each as the piece it
/// would be alone (A-870 piece 1), into `out` (the encoder's buffer, lent cleared; goal 93, main's ruling of
/// 2026-11-25: a read made a buffer of entries and a heap buffer an entry, about a third of a push's allocations at 2,000
/// changesets): read through the stores' pre-images (F2), so a page is the cut's moment whatever changed after it, and
/// only until the entries it visits pass `cap` bytes (where it stopped short of the range, the coordinate it stopped at:
/// a page a gap left can hold the family's every entry). Where no cut froze the range, the entries now. The entries now
/// whatever the cut, all of them, where `cap` is none (test support: the oracle's look at the shard).
fn family_entries(
  state: &ShardState,
  family: crate::image_pages::Family,
  ((lo, hi), cap): ((u64, u64), Option<usize>),
  out: &mut Vec<crate::image_pages::Entry>,
) -> Option<u64> {
  use crate::image_pages::{EntryBytes, Family};
  use crate::vcs_store::homes;
  let content = state.vcs_stores.content();
  match family {
    Family::Windows => {
      let windows = crate::vcs_store::chunk_windows(&state.vcs_stores)?;
      let (pieces, more) = match cap {
        Some(cap) => windows.pieces_at_cut((lo, hi), (cap, crate::image_pages::ENTRY_HEAD)),
        None => (windows.pieces_in(lo, hi), None),
      };
      out.extend(pieces.into_iter().map(|(handle, bytes)| {
        (
          handle,
          piece_key(KIND_VCS_WINDOW, [0; 16], handle),
          EntryBytes::owned(bytes),
        )
      }));
      more
    }
    Family::Lists => list_entries(content?, ((lo, hi), cap), out),
    Family::Names => {
      let content = content?;
      let (names, more) = match cap {
        Some(cap) => content.names_at_cut((lo, hi), (cap, crate::image_pages::ENTRY_HEAD)),
        None => (content.names_in(lo, hi).collect(), None),
      };
      out.extend(names.into_iter().map(|(identity, root)| {
        (
          coordinate_of(&identity),
          vcs_node_key(KIND_VCS_NAME, &identity),
          EntryBytes::of(&[identity.0.as_slice(), root.0.as_slice()]),
        )
      }));
      more
    }
    Family::Aways => away_entries(content?, ((lo, hi), cap), out),
    Family::RegionHolds => {
      let (holds, more) = match cap {
        Some(cap) => homes::region_held_at_cut((lo, hi), (cap, crate::image_pages::ENTRY_HEAD)),
        None => (homes::region_held_in(lo, hi), None),
      };
      out.extend(holds.into_iter().map(|(identity, owners)| {
        let mut bytes = identity.0.to_vec();
        for owner in &owners {
          owner.encode_into(&mut bytes);
        }
        (
          coordinate_of(&identity),
          vcs_node_key(KIND_VCS_REGION_HOLD, &identity),
          EntryBytes::owned(bytes),
        )
      }));
      more
    }
    Family::Landed => {
      let (records, more) = match cap {
        Some(cap) => homes::landed_at_cut((lo, hi), (cap, crate::image_pages::ENTRY_HEAD)),
        None => (homes::landed_in(lo, hi), None),
      };
      out.extend(records.into_iter().map(|(identity, landed)| {
        let (kind, bytes) = landed_kind(&identity, &landed);
        (
          coordinate_of(&identity),
          vcs_node_key(kind, &identity),
          EntryBytes::owned(bytes),
        )
      }));
      more
    }
  }
}

/// The coordinate a committed entry of `family` lies at, read back from its key and bytes as [`family_entries`] made
/// them (A-930: what a cut of a committed piece places its entries by): a window's handle is its key's position; a
/// window let go's number is its bytes' last eight (A-923); every other family's is its identity's first eight bytes,
/// which its key's object begins with. None for a form no build writes now (an away before A-923) or a foreign kind.
pub(crate) fn entry_coordinate(
  family: crate::image_pages::Family,
  key: &PieceKey,
  bytes: &[u8],
) -> Option<u64> {
  use crate::image_pages::Family;
  let (kind, _, position) = split_key(key);
  match family {
    Family::Windows => (kind == KIND_VCS_WINDOW).then_some(position),
    Family::Aways => {
      let number = bytes.last_chunk::<{ size_of::<u64>() }>()?;
      (kind == KIND_VCS_AWAY).then(|| u64::from_le_bytes(*number))
    }
    Family::Lists | Family::Names | Family::RegionHolds | Family::Landed => key
      .get(KEY_OBJECT_AT..KEY_OBJECT_AT.saturating_add(size_of::<u64>()))?
      .try_into()
      .ok()
      .map(u64::from_be_bytes),
  }
}

/// [`family_entries`] of the content store's lists.
fn list_entries(
  content: &slates_vcs::ContentStore,
  ((lo, hi), cap): ((u64, u64), Option<usize>),
  out: &mut Vec<crate::image_pages::Entry>,
) -> Option<u64> {
  use crate::image_pages::EntryBytes;
  let (lists, more) = match cap {
    Some(cap) => content.lists_at_cut((lo, hi), (cap, crate::image_pages::ENTRY_HEAD)),
    None => (
      content
        .lists_in(lo, hi)
        .map(|(identity, bytes)| (identity, Box::from(bytes)))
        .collect(),
      None,
    ),
  };
  out.extend(lists.into_iter().map(|(identity, bytes)| {
    (
      coordinate_of(&identity),
      vcs_node_key(KIND_VCS_LIST, &identity),
      EntryBytes::of(&[identity.0.as_slice(), &bytes]),
    )
  }));
  more
}

/// [`family_entries`] of the content store's windows let go, each at its let-go number (A-923).
fn away_entries(
  content: &slates_vcs::ContentStore,
  ((lo, hi), cap): ((u64, u64), Option<usize>),
  out: &mut Vec<crate::image_pages::Entry>,
) -> Option<u64> {
  use crate::image_pages::EntryBytes;
  let (aways, more) = match cap {
    Some(cap) => content.aways_at_cut((lo, hi), (cap, crate::image_pages::ENTRY_HEAD)),
    None => (content.aways_in(lo, hi).collect(), None),
  };
  #[cfg(test)]
  if AWAYS_BEFORE_A923.with(core::cell::Cell::get) {
    out.extend(aways.into_iter().map(|(at, len)| {
      (
        at.number,
        vcs_node_key(KIND_VCS_AWAY_RETIRED, &at.identity),
        EntryBytes::of(&[at.identity.0.as_slice(), &len.to_le_bytes()]),
      )
    }));
    return more;
  }
  out.extend(aways.into_iter().map(|(at, len)| {
    (
      at.number,
      vcs_node_key(KIND_VCS_AWAY, &at.identity),
      EntryBytes::of(&[
        at.identity.0.as_slice(),
        &len.to_le_bytes(),
        &at.number.to_le_bytes(),
      ]),
    )
  }));
  more
}

/// Drains the chunk windows' changed handles into the encoder, skipping work when none changed.
fn drain_windows(state: &mut ShardState) {
  let ShardState {
    vcs_stores,
    image_encoder,
    ..
  } = state;
  let Some(windows) = crate::vcs_store::chunk_windows_mut(vcs_stores) else {
    return;
  };
  let handles = windows.changed_handles();
  if handles.is_empty() {
    return;
  }
  image_encoder.mark(crate::image_pages::Family::Windows, handles);
  windows.clear_changes();
}

/// Drains the content store's changed lists, names and let-go numbers into the encoder in one pass (calling
/// `ContentStore::changes` once instead of once per family), skipping `clear_changes` when none changed.
fn drain_content(state: &mut ShardState) {
  use crate::image_pages::Family;
  let ShardState {
    vcs_stores,
    image_encoder,
    ..
  } = state;
  let Some(content) = vcs_stores.content_mut() else {
    return;
  };
  let mut drained = false;
  {
    let (lists, names) = content.changes();
    if !lists.is_empty() {
      image_encoder.mark(
        Family::Lists,
        lists.iter().map(|(identity, _)| coordinate_of(identity)),
      );
      drained = true;
    }
    if !names.is_empty() {
      image_encoder.mark(
        Family::Names,
        names.iter().map(|(identity, _)| coordinate_of(identity)),
      );
      drained = true;
    }
  }
  // The Aways family's coordinates are let-go numbers (A-923).
  let aways = content.away_changes();
  if !aways.is_empty() {
    image_encoder.mark(Family::Aways, aways);
    drained = true;
  }
  if drained {
    content.clear_changes();
  }
}

/// Drains homes' changed region holds and landed records into the encoder, skipping work when empty.
fn drain_homes(state: &mut ShardState) {
  use crate::image_pages::Family;
  let region = crate::vcs_store::homes::region_changes();
  if !region.is_empty() {
    state.image_encoder.mark(
      Family::RegionHolds,
      region.iter().map(|(identity, _)| coordinate_of(identity)),
    );
    crate::vcs_store::homes::region_changes_committed();
  }
  let landed = crate::vcs_store::homes::landed_changes();
  if !landed.is_empty() {
    state.image_encoder.mark(
      Family::Landed,
      landed
        .iter()
        .map(|(identity, _, _)| coordinate_of(identity)),
    );
    crate::vcs_store::homes::landed_changes_committed();
  }
}

/// A held checkpoint's piece (A-404), keyed by its green.
fn checkpoint_piece(
  object: ObjectId,
  held: &crate::merge_service::HeldCheckpoint,
) -> slates_vfs::recover::HeldPiece {
  slates_vfs::recover::HeldPiece {
    key: piece_key(KIND_REPLICA_CHECKPOINT, object.0, 0),
    bytes: held.to_piece(),
  }
}

/// One live log's kept piece (A-344): what this shard's owner side keeps of `volume`'s log across a restart.
fn owned_piece(
  volume: [u8; 16],
  owned: crate::live_ship::OwnedLive,
) -> slates_vfs::recover::HeldPiece {
  slates_vfs::recover::HeldPiece {
    key: piece_key(KIND_LIVE_OWNED, volume, 0),
    bytes: owned.to_bytes(),
  }
}

/// The pieces carried whole and compared by their bytes: the mirror records, only when not empty. (Owed: carried by
/// their own changes, as the registers, the live copies and, since A-376, the content hold are.)
fn whole_pieces(state: &ShardState) -> BTreeMap<PieceKey, Vec<u8>> {
  let mut pieces = BTreeMap::new();
  if !state.mirror_records.is_empty() {
    let mirrored: Vec<Vec<u8>> = state
      .mirror_records
      .iter()
      .map(|(_, record)| record.encode())
      .collect();
    pieces.insert(piece_key(KIND_MIRRORED, [0; 16], 0), mirrored.to_bytes());
  }
  pieces
}

/// One held register's head piece: its object and the acceptor's durable state but its positions, in the acceptor's one
/// encoding (`Acceptor::persisted_head`, A-251, A-367), its moved-from owner included.
fn register_head_piece(object: ObjectId, acceptor: &Acceptor) -> slates_vfs::recover::HeldPiece {
  let register = HeldRegister {
    object: object.0,
    acceptor: acceptor.persisted_head(),
  };
  slates_vfs::recover::HeldPiece {
    key: piece_key(KIND_REGISTER, object.0, 0),
    bytes: register.to_bytes(),
  }
}

/// One accepted position's piece (A-367), keyed by its object and sequence.
fn position_piece(
  (object, sequence): (ObjectId, u64),
  epoch: slates_db::register::HostEpoch,
  value: &[u8],
) -> slates_vfs::recover::HeldPiece {
  let position = HeldPosition {
    epoch: epoch.0,
    value: value.to_vec(),
  };
  slates_vfs::recover::HeldPiece {
    key: piece_key(KIND_REGISTER_POSITION, object.0, sequence),
    bytes: position.to_bytes(),
  }
}

/// A live copy's head piece and its entries' pieces from slot `from` on.
fn live_pieces(
  object: ObjectId,
  held: &crate::live_ship::Held,
  from: u64,
) -> Vec<slates_vfs::recover::HeldPiece> {
  let mut pieces = vec![slates_vfs::recover::HeldPiece {
    key: piece_key(KIND_LIVE_HEAD, object.0, 0),
    bytes: held.head_of(object).to_bytes(),
  }];
  let (first, end) = held.slots();
  for slot in first.max(from)..end {
    if let Some(entry) = held.entry_at(slot) {
      pieces.push(slates_vfs::recover::HeldPiece {
        key: piece_key(KIND_LIVE_ENTRY, object.0, slot),
        bytes: entry.to_vec(),
      });
    }
  }
  pieces
}

/// What of the held pieces the committed journal holds that the tracked maps cannot tell (A-270): the whole pieces'
/// bytes, compared at each publication; each live copy's published slots, so a delta drops the ones it no longer
/// holds and adds only the new ones; and each held register's published positions (A-367), so a register dropped whole
/// has each of its position pieces removed. The last is a sequence a position the journal carries, beside a position the
/// register itself keeps whole.
#[derive(Debug, Default)]
pub(crate) struct PublishedHeld {
  whole: BTreeMap<PieceKey, Vec<u8>>,
  live: BTreeMap<ObjectId, (u64, u64)>,
  registers: BTreeMap<ObjectId, std::collections::BTreeSet<(ObjectId, u64)>>,
  /// The entries an image before A-870 kept a piece each: removed by the next delta, which carries them in pages.
  legacy: Vec<PieceKey>,
}

/// The held pieces a delta carries (A-270): those put and those removed since the last committed publication, and the
/// whole pieces as they now are, to adopt once it commits ([`held_committed`]).
pub(crate) struct HeldChanges {
  /// The pieces put, each whole.
  pub(crate) put: Vec<slates_vfs::recover::HeldPiece>,
  /// The keys removed.
  pub(crate) removed: Vec<PieceKey>,
  /// The whole pieces as they now are, adopted once the delta commits.
  pub(crate) whole: BTreeMap<PieceKey, Vec<u8>>,
  /// The kept pieces of owned live logs it changes (A-344), kept once it commits (`live_ship::owned_committed`).
  pub(crate) owned: Vec<([u8; 16], Option<crate::live_ship::OwnedLive>)>,
  /// Whether it carries the paged families' cut (A-870 piece 2): none while a change is not yet encoded
  /// ([`image_committed`]).
  pub(crate) image_carried: bool,
}

/// What a delta carries of held register `object` (A-367): its head, and the positions its acceptor names written (put
/// while held, removed when not) and dropped (removed); or, dropped whole, its head and every position published. An
/// acceptor that keeps no changes (one made outside `fleet::hold_checked_record` and recovery, a test's), or whose
/// changes do not account for its positions against what was published (one put in place of another under the same
/// object), puts every position it holds and removes every published one it does not: the whole register, as its
/// pieces.
fn register_changes(
  state: &ShardState,
  object: ObjectId,
  (put, removed): (&mut Vec<slates_vfs::recover::HeldPiece>, &mut Vec<PieceKey>),
) {
  let published = state.published_held.registers.get(&object);
  let Some(acceptor) = state.holder_records.get(&object) else {
    removed.push(piece_key(KIND_REGISTER, object.0, 0));
    removed.extend(
      published
        .into_iter()
        .flatten()
        .map(|(position, sequence)| piece_key(KIND_REGISTER_POSITION, position.0, *sequence)),
    );
    return;
  };
  put.push(register_head_piece(object, acceptor));
  match acceptor
    .changes()
    .filter(|changes| changes_cover(acceptor, changes, published))
  {
    Some(changes) => {
      for &(position, sequence) in &changes.written {
        match acceptor.position(position, sequence) {
          Some((epoch, value)) => put.push(position_piece((position, sequence), epoch, value)),
          None => removed.push(piece_key(KIND_REGISTER_POSITION, position.0, sequence)),
        }
      }
      removed.extend(
        changes
          .dropped
          .iter()
          .map(|(position, sequence)| piece_key(KIND_REGISTER_POSITION, position.0, *sequence)),
      );
    }
    None => {
      put.extend(
        acceptor
          .positions()
          .map(|(position, sequence, epoch, value)| {
            position_piece((position, sequence), epoch, value)
          }),
      );
      removed.extend(
        published
          .into_iter()
          .flatten()
          .filter(|(position, sequence)| acceptor.position(*position, *sequence).is_none())
          .map(|(position, sequence)| piece_key(KIND_REGISTER_POSITION, position.0, *sequence)),
      );
    }
  }
}

/// Whether `changes` account for every position `acceptor` holds against what was `published` of it (A-367): the
/// published positions, with those written that were not published and without those dropped that were, number exactly
/// what it holds. An acceptor put in place of another under the same object fails it, since its changes name only its
/// own accepts, so its whole register is carried instead.
fn changes_cover(
  acceptor: &Acceptor,
  changes: &slates_db::register::PositionChanges,
  published: Option<&std::collections::BTreeSet<(ObjectId, u64)>>,
) -> bool {
  let published_count = published.map_or(0, std::collections::BTreeSet::len);
  let added = changes
    .written
    .iter()
    .filter(|position| !published.is_some_and(|published| published.contains(position)))
    .count();
  let gone = changes
    .dropped
    .iter()
    .filter(|position| published.is_some_and(|published| published.contains(position)))
    .count();
  published_count.saturating_add(added).checked_sub(gone) == Some(acceptor.position_count())
}

/// The content hold's pieces changed since the last committed publication (A-376): each held now put, each gone
/// removed.
fn content_hold_changes(
  state: &ShardState,
  (put, removed): (&mut Vec<slates_vfs::recover::HeldPiece>, &mut Vec<PieceKey>),
) {
  for piece in state.held_content.changed_pieces() {
    match state.held_content.piece_bytes(piece) {
      Some(bytes) => put.push(slates_vfs::recover::HeldPiece {
        key: hold_piece_key(piece),
        bytes,
      }),
      None => removed.push(hold_piece_key(piece)),
    }
  }
}

/// A live copy's changes since the last committed publication: its head and the entries in slots past the published
/// ones put, and the published slots it dropped removed; a copy let go removes its head and every published slot.
fn live_copy_changes(
  state: &ShardState,
  object: ObjectId,
  (put, removed): (&mut Vec<slates_vfs::recover::HeldPiece>, &mut Vec<PieceKey>),
) {
  let published = state.published_held.live.get(&object).copied();
  let Some(held) = state.live.held.get(&object) else {
    removed.push(piece_key(KIND_LIVE_HEAD, object.0, 0));
    if let Some((published_first, published_end)) = published {
      removed.extend(
        (published_first..published_end).map(|slot| piece_key(KIND_LIVE_ENTRY, object.0, slot)),
      );
    }
    return;
  };
  let (first, end) = held.slots();
  // A copy's slots only move forward, and a copy made again starts at or above the shard's slot floor, so every slot
  // below the published end that it still holds is the published entry.
  let (published_first, published_end) = published.unwrap_or((first, first));
  put.extend(live_pieces(object, held, published_end));
  removed.extend(
    (published_first..published_end.min(first))
      .chain(end.max(published_first)..published_end)
      .map(|slot| piece_key(KIND_LIVE_ENTRY, object.0, slot)),
  );
}

/// The replica checkpoints changed since the last committed publication (A-404): each kept now put, each dropped
/// removed.
fn checkpoint_changes(
  state: &ShardState,
  (put, removed): (&mut Vec<slates_vfs::recover::HeldPiece>, &mut Vec<PieceKey>),
) {
  for object in &state.merge.checkpoints_changed {
    match state.merge.checkpoints.get(object) {
      Some(held) => put.push(checkpoint_piece(*object, held)),
      None => removed.push(piece_key(KIND_REPLICA_CHECKPOINT, object.0, 0)),
    }
  }
}

/// What a delta carries of the held pieces since the last committed publication (A-270): a whole piece whose bytes
/// differ; of every register its tracked map marked, its head and the positions its acceptor accepted or dropped since
/// (A-367), or, dropped whole, the head and every position published; and of a live copy, its head, the entries in slots
/// past the published ones, and the published slots it dropped. The work is the changes', not the holder's.
pub(crate) fn held_changes(state: &ShardState) -> HeldChanges {
  let whole = whole_pieces(state);
  let mut put = Vec::new();
  let mut removed = Vec::new();
  for (key, bytes) in &whole {
    if state.published_held.whole.get(key) != Some(bytes) {
      put.push(slates_vfs::recover::HeldPiece {
        key: *key,
        bytes: bytes.clone(),
      });
    }
  }
  removed.extend(
    state
      .published_held
      .whole
      .keys()
      .filter(|key| !whole.contains_key(*key))
      .copied(),
  );
  for object in state.holder_records.changed() {
    register_changes(state, *object, (&mut put, &mut removed));
  }
  // The content hold's pieces it changed since the last committed publication (A-376): each held now put, each gone
  // removed. The hold's whole image was re-encoded at every publication and re-put whenever it changed, which at f > 0
  // is every version of a green its holder takes.
  content_hold_changes(state, (&mut put, &mut removed));
  for object in state.live.held.changed() {
    live_copy_changes(state, *object, (&mut put, &mut removed));
  }
  // The replica checkpoints this holder changed since the last committed publication (A-404): each kept now put, each
  // dropped removed.
  checkpoint_changes(state, (&mut put, &mut removed));
  // The state-log parts this shard owes as their logs' owner, held or let go since then (A-921's second mode).
  owed_part_changes(state, (&mut put, &mut removed));
  // The repository content store's and homes' entries kept or let go since then, a page each change lies in (A-870
  // piece 1): windows (A-727 slice a3), lists, names and windows let go (a3b), region holds (A-724 piece 8c) and landed
  // records (goal 93 item 2b(b)).
  let image_carried = image_cut(state, &mut removed);
  // The live logs this shard ships whose kept piece this publication changes (A-344): each captured one at the position
  // its coming entry takes, and each marked; a log let go has its piece removed.
  let owned = crate::live_ship::owned_changes(state);
  for (volume, piece) in &owned {
    match piece {
      Some(piece) => put.push(owned_piece(*volume, *piece)),
      None => removed.push(piece_key(KIND_LIVE_OWNED, *volume, 0)),
    }
  }
  HeldChanges {
    put,
    removed,
    whole,
    owned,
    image_carried,
  }
}

/// The kept pieces of owned live logs a checkpoint's held image carries (A-344), for `live_ship::owned_committed` once it
/// commits. A piece that does not decode is left out: the image was made here, so it never happens.
pub(crate) fn owned_of(
  pieces: &[slates_vfs::recover::HeldPiece],
) -> Vec<([u8; 16], Option<crate::live_ship::OwnedLive>)> {
  pieces
    .iter()
    .filter_map(|piece| {
      let (kind, volume, _) = split_key(&piece.key);
      (kind == KIND_LIVE_OWNED).then_some(())?;
      let owned = crate::live_ship::OwnedLive::from_bytes(&piece.bytes).ok()?;
      Some((volume, Some(owned)))
    })
    .collect()
}

/// Adopts what a committed publication carried of the paged families (A-870 piece 2): where it carried the encoder's
/// cut (`carried`), that cut is the committed one, the pieces an image before A-870 kept one an entry are gone, and the
/// windows it carried are durable, so every homes ticket kept before it answers so (A-724 with A-727 a3). Where a change
/// was not yet encoded it carried the committed cut again: every block the arena would free at this commit is kept (the
/// cut may name it, A-64's rule), the publication is counted skipped and owed, and a task encodes on and publishes once
/// caught up ([`image_catch_up`]).
pub(crate) fn image_committed(state: &mut ShardState, carried: bool) {
  let carried_cut = state.image_encoder.committed(carried);
  if carried {
    state.published_held.legacy.clear();
    cut_ended(state);
    // F2: the changes since the cut's moment are the next cut's, begun now and owed, so a ticket kept after the cut is
    // never left with nothing to publish it (main 01a20182, 2026-11-23).
    let next = image_begin(state);
    if let Some(generation) = carried_cut {
      crate::vcs_store::homes::image_published(generation);
    }
    if !next {
      // Nothing changed since the cut's moment (or none was in flight): the image is the shard's now, so every window
      // kept before this publication is in it. Changes since the moment whose cut is not due (A-930's cadence: the
      // catch-up's chain stops there, plan (a)) are not in it, so no ticket is published past them: theirs wait for
      // the cut the next publication asks for, or the sweep's.
      if state.image_encoder.deferred() {
        state.count(IMAGE_CHAIN_STOPPED, 1);
      } else {
        crate::vcs_store::homes::publication_committed();
      }
      return;
    }
  } else {
    state.store.content.arena_mut().capture_deferred();
    state.count(IMAGE_SKIPPED, 1);
  }
  let lag = state.image_encoder.skipped();
  state.count_max(IMAGE_LONGEST_LAG, lag);
  spawn_catch_up(state, None);
}

/// Spawns [`image_catch_up`] if none is already live on this shard; records `on_started` when spawned, or releases
/// `catching_up` for that token and counts [`IMAGE_CATCH_UP_REFUSED`] if the runtime refuses the spawn.
fn spawn_catch_up(state: &mut ShardState, on_started: Option<&'static str>) {
  let Some(token) = state.image_encoder.start_catching_up() else {
    return;
  };
  let started =
    slates_rt::futures::spawn(image_catch_up(token)).and_then(slates_rt::futures::detach);
  if started.is_ok() {
    if let Some(counter) = on_started {
      state.count(counter, 1);
    }
  } else {
    let _ = state.image_encoder.stop_catching_up(token);
    state.count(IMAGE_CATCH_UP_REFUSED, 1);
  }
}

/// Releases [`crate::image_pages::Encoder::catching_up`] for its exact ownership token if [`image_catch_up`] is dropped
/// before its loop ends (cancellation safety by construction, §3). A stale token never clears a newer task's ownership,
/// and any refused borrow or retention check during drop is counted via `with_state_counted`.
struct CatchUpGuard(Option<u64>);

impl Drop for CatchUpGuard {
  fn drop(&mut self) {
    if let Some(token) = self.0.take() {
      let _ = crate::state::with_state_counted(|state| {
        let _ = state.image_encoder.stop_catching_up(token);
      });
    }
  }
}

/// Encodes a turn at a time, yielding between, until no publication is owed or a catch-up publication is refused
/// (A-870 piece 2): what a publication that found a change not yet encoded leaves owed. Ends where the shard's state is
/// gone, or once another path (`borrow_closed`, a publication) already committed the owed cut.
async fn image_catch_up(token: u64) {
  let mut guard = CatchUpGuard(Some(token));
  loop {
    let keep_going =
      crate::state::with_state_counted(|state| image_catch_up_task_slice(state, token));
    if keep_going != Some(true) {
      if keep_going == Some(false) {
        guard.0 = None;
      }
      return;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// One wake of [`image_catch_up`]: exits without starting a new cut if nothing is owed (closing the race where
/// `borrow_closed` or a publication committed the previous cut while this task was yielded, which previously began an
/// unowed cut that never published and spun `borrow_closed` on every subsequent borrow). Returns `true` while this task
/// should yield and continue driving an owed cut, `false` once it has released `catching_up` for `token` and should
/// exit.
pub(crate) fn image_catch_up_task_slice(state: &mut ShardState, token: u64) -> bool {
  if !state.image_encoder.owed() {
    let _ = state.image_encoder.stop_catching_up(token);
    return false;
  }
  let before = state
    .refusals
    .get(IMAGE_CATCH_UP_PUBLISH_REFUSED)
    .copied()
    .unwrap_or(0);
  let ended = image_catch_up_slice(state);
  if !ended {
    return true;
  }
  let refused = state
    .refusals
    .get(IMAGE_CATCH_UP_PUBLISH_REFUSED)
    .copied()
    .unwrap_or(0)
    > before;
  if !refused && state.image_encoder.owed() {
    return true;
  }
  let _ = state.image_encoder.stop_catching_up(token);
  false
}

/// Format: the status counter of catch-up slices a closing borrow ran because the frees held for the cut in flight had
/// passed what it had left to encode ([`borrow_closed`]).
pub(crate) const IMAGE_CUT_PAID_SLICES: &str = "vcs_store.image.cut_paid_slices";

/// Format: the status counter of the bytes of held frees the shard's budget could not take ([`charge_held`]): where it
/// had no unpromised capacity left for them, its admittable room already none.
pub(crate) const IMAGE_HELD_CHARGE_SHORT: &str = "vcs_store.image.held_charge_short_bytes";

/// The frees held for an image charged to the shard's budget, trued up to [`held_now`] (§4.2 atomic admission:
/// `physical_used` includes every resident copy, and a held free's block is still allocated). Before 2026-11-28 they
/// were credited back with their windows, so admission saw room the arena lacked, and a put the arena had no block for
/// grew it from its pool (main's 57k on 3d24ec5b3, run 1: capacity 6,067,585,024 bytes). Taken from unpromised
/// capacity as a reservation is (`ShardBudget::reserve`), apart from the snapshot-retained bytes the status reports:
/// where that falls short, the most it can take, the rest counted ([`IMAGE_HELD_CHARGE_SHORT`]), so the shard admits
/// nothing more until the frees are released.
pub(crate) fn charge_held(state: &mut ShardState) {
  let held = held_now(state);
  let charged = state.vcs_stores.held_charged;
  if held <= charged {
    state.store.budget.release(slates_mem::budget::Reservation {
      bytes: charged.saturating_sub(held),
    });
    state.vcs_stores.held_charged = held;
    return;
  }
  let more = held.saturating_sub(charged);
  let taken = more.min(state.store.budget.admittable());
  if taken > 0
    && let Ok(reserved) = state.store.budget.reserve(taken)
  {
    state.vcs_stores.held_charged = charged.saturating_add(reserved.bytes);
  }
  let short = more.saturating_sub(state.vcs_stores.held_charged.saturating_sub(charged));
  if short > 0 {
    state.count(IMAGE_HELD_CHARGE_SHORT, short);
  }
}

/// A borrow of the shard's state closed (`state::try_with_state`): where a cut is in flight and the frees held for it
/// have passed what it has left to encode, the step that freed past it pays for the cut here, one catch-up slice
/// ([`image_catch_up_slice`]: the larger of a copy slice and that excess), counted ([`IMAGE_CUT_PAID_SLICES`]). The
/// slice ends the cut, its publication with it, once the held frees reach twice what it has left. So the frees held
/// for a cut stay within twice its cost and one borrow's frees, whatever time the scheduler gives the catch-up task
/// (CLAUDE.md section 2 item 8; main's 57k of 2026-11-28, run 1 at load 82-91: 3.68 GB held for one cut nothing
/// turned, since both the held frees' bound and the pause's lag were counted in turns). At a borrow's end, as the
/// catch-up task's own slices run, never inside a step; and not inside a lend, since a publication reads the shard's
/// own chunk store, a placeholder then.
pub(crate) fn borrow_closed(state: &mut ShardState) {
  charge_held(state);
  if !state.image_encoder.cut_is_in_flight()
    || !state.image_encoder.owed()
    || state.vcs_stores.chunks_lent()
  {
    return;
  }
  let held = held_now(state);
  let left = state
    .image_encoder
    .in_flight_left(u64::try_from(page_bytes(state)).unwrap_or(u64::MAX));
  if held <= left {
    return;
  }
  state.count(IMAGE_CUT_PAID_SLICES, 1);
  let refused = |state: &ShardState| {
    state
      .refusals
      .get(IMAGE_CATCH_UP_PUBLISH_REFUSED)
      .copied()
      .unwrap_or(0)
  };
  let before = refused(state);
  let _ended = image_catch_up_slice(state);
  // The slice encoded the cut and its publication was refused: the elective let-gos wait for its commit rather than
  // free past the bound (main's ruling of 2026-11-28 01:13, the typed answer at item 2's bound). A cut its slice left in
  // flight for any other reason (no publication owed yet, pages a split put back) pauses nothing: the next borrow pays
  // again.
  if refused(state) > before {
    state.image_encoder.pause_for_held();
    state.count(IMAGE_HELD_PAUSES, 1);
  }
}

/// Format: the status counter of borrows whose catch-up slice encoded the cut and was refused its publication, pausing
/// the elective let-gos until the cut commits ([`borrow_closed`]).
pub(crate) const IMAGE_HELD_PAUSES: &str = "vcs_store.image.held_pauses";

/// One wake of the catch-up ([`image_catch_up`]): its steps until it ends or a copy slice's bytes are spent
/// (`DaemonConfig::copy_slice_bytes`: the measured memcpy rate times half the step quantum, the share copy-bound work
/// takes of a step). A turn spends the paged families' page size, which a test sets far below the slice, so the slice,
/// not the turn, is what a wake spends: the shard's own owed work, a step's share of it a yield, whatever the page size
/// (main 01a20182's ruling (a) of 2026-11-23 19:16). Whether it ended.
///
/// A wake spends more once the frees held for the committed image pass what the cut in flight has left to encode
/// (A-930's cadence; main's 57k of 2026-11-27: a long cut held its window frees, 4.7 GB, until it committed): the
/// larger of a copy slice and that excess. So once they pass the cut's cost a wake encodes at least as much as they
/// passed it by, and once they pass twice the cut's cost the cut ends in that wake. The bound: the frees held while a
/// cut is in flight are at most twice its cost and one wake's frees, and the next cut is then due at once, its held
/// frees counted ([`held_now`], `Encoder::due`), so what is held is at most the free rate times a cut's duration and
/// the commit gap, both kept bounded so.
pub(crate) fn image_catch_up_slice(state: &mut ShardState) -> bool {
  image_drain(state);
  let held = held_now(state);
  let left = state
    .image_encoder
    .in_flight_left(u64::try_from(page_bytes(state)).unwrap_or(u64::MAX));
  let slice = state
    .config
    .copy_slice_bytes()
    .max(held.saturating_sub(left));
  let mut spent = 0u64;
  loop {
    let (ended, bytes) = image_catch_up_step_inner(state, false);
    if ended {
      return true;
    }
    spent = spent.saturating_add(bytes);
    if spent >= slice {
      return false;
    }
  }
}

/// One step of the catch-up ([`image_catch_up`]): a turn, and where the cut is wholly encoded the catch-up's end and its
/// publication. Whether it ended, and the bytes the turn spent.
#[cfg(test)]
pub(crate) fn image_catch_up_step(state: &mut ShardState) -> (bool, u64) {
  image_catch_up_step_inner(state, true)
}

/// Shared body of [`image_catch_up_step`] and [`image_catch_up_slice`]: drains pending store changes only when `drain`
/// is true (once per slice, since nothing mutates stores between steps inside one exclusive borrow). Never clears
/// `catching_up`, which belongs solely to the spawned [`image_catch_up`] task.
fn image_catch_up_step_inner(state: &mut ShardState, drain: bool) -> (bool, u64) {
  let turned = image_turn_inner(state, drain);
  if !turned.caught_up {
    // A turn of no bytes popped pages of no entry: the cut's pages are finite, so the slice still ends.
    return (false, turned.bytes.max(1));
  }
  if state.image_encoder.owed() {
    if catch_up_publication(state).is_err() {
      // Refused (its room, a recovery not complete, …): the publication stays owed, never dropped, and the shard's
      // sweep, which an owed publication with no catch-up arms (`idle_sweep::after_borrow`), begins it again
      // (`image_retry_owed`); counted.
      state.count(IMAGE_CATCH_UP_PUBLISH_REFUSED, 1);
    } else {
      // Release any idle arena extents freed once the caught-up publication committed.
      crate::vcs_store::release_excess_extents(state);
    }
  }
  (true, turned.bytes)
}

/// Format: the status counter of image cuts begun (F2).
pub(crate) const IMAGE_CUTS: &str = "vcs_store.image.cuts";
/// Format: the status counter of pre-images kept of entries a cut's pages held at its moment (F2: at most E, the
/// entries in those pages then).
pub(crate) const IMAGE_CUT_PREIMAGES_OLD: &str = "vcs_store.image.cut_preimages_old";
/// Format: the status counter of absent markers kept of keys a cut's pages lacked at its moment (F2: at most I, the
/// inserts into those pages while the cut is encoded).
pub(crate) const IMAGE_CUT_PREIMAGES_ABSENT: &str = "vcs_store.image.cut_preimages_absent";
/// Format: the status counter of the most bytes of pre-images the changes between two encoder turns copied: the cost a
/// cut adds to the steps that change its pages (F2).
pub(crate) const IMAGE_LONGEST_CUT_STEP_BYTES: &str = "vcs_store.image.longest_cut_step_bytes";
/// Format: the status counter of frozen ranges and pre-images left when a cut's publication committed: every page is
/// thawed as it is encoded, so any is a bug signal (F2).
pub(crate) const IMAGE_CUT_LEFT: &str = "vcs_store.image.cut_left";
/// Format: the status counter of publications that carried no paged page, a change not yet encoded (A-870 piece 2).
pub(crate) const IMAGE_SKIPPED: &str = "vcs_store.image.publications_skipped";
/// Format: the status counter of cuts whose commit began no next cut, changes since its moment waiting for a cut not
/// yet due (A-930's cadence, plan (a) of 2026-11-27: the byte rule gates only the catch-up's chain; every publication
/// asks, so none defers).
pub(crate) const IMAGE_CHAIN_STOPPED: &str = "vcs_store.image.chain_stopped";
/// The bytes the shard holds freed for the committed image: the content arena's deferred frees (A-64), and the window
/// chunks its repository content store holds outside them, freed while a cut in flight may name them or owed a free at
/// the next lend (`arena_windows::ChunkWindows::held_outside_the_arena`). Before 2026-11-27 only the first was counted,
/// so a long cut's held chunks (main's 57k: 4.7 GB) were seen only when the next lend freed them into the arena. The
/// arena is read from the lent chunk store inside a lend, the shard's own store being a placeholder then.
pub(crate) fn held_now(state: &ShardState) -> u64 {
  let (deferred, for_cut, owed) = held_parts(state);
  deferred.saturating_add(for_cut).saturating_add(owed)
}

/// [`held_now`] by where each byte is held: the arena's deferred frees, the window chunks held for the cut in flight,
/// and those owed a free at the next lend (`ChunkWindows::held_outside_parts`).
pub(crate) fn held_parts(state: &ShardState) -> (u64, u64, u64) {
  let windows = crate::vcs_store::chunk_windows(&state.vcs_stores);
  let arena = windows
    .map(crate::vcs_store::arena_windows::ChunkWindows::lent_chunks)
    .filter(|chunks| chunks.arena().capacity() > 0)
    .unwrap_or(&state.store.content)
    .arena();
  let (for_cut, owed) = windows.map_or(
    (0, 0),
    crate::vcs_store::arena_windows::ChunkWindows::held_outside_parts,
  );
  (
    u64::try_from(arena.deferred_bytes()).unwrap_or(u64::MAX),
    for_cut,
    owed,
  )
}

/// [`held_now`] read through a content store its shard's chunk store is lent to: inside a lend, where the shard's own
/// store is a placeholder and the state is borrowed by the step (`hg_push`'s intake slice).
pub(crate) fn held_lent(content: &slates_vcs::ContentStore) -> u64 {
  content
    .storage()
    .as_any()
    .and_then(|any| any.downcast_ref::<crate::vcs_store::arena_windows::ChunkWindows>())
    .map_or(0, |windows| {
      u64::try_from(windows.lent_chunks().arena().deferred_bytes())
        .unwrap_or(u64::MAX)
        .saturating_add(windows.held_outside_the_arena())
    })
}

/// The bytes of slabs sealed since the latest cut began whose frees the shard's windows saw held all the same
/// (`ChunkWindows::fresh_held`, (ii)'s reading of an uncapture's reach), read through `content` as [`held_lent`] reads.
pub(crate) fn fresh_held_lent(content: &slates_vcs::ContentStore) -> u64 {
  content
    .storage()
    .as_any()
    .and_then(|any| any.downcast_ref::<crate::vcs_store::arena_windows::ChunkWindows>())
    .map_or(0, crate::vcs_store::arena_windows::ChunkWindows::fresh_held)
}

/// [`fresh_held_lent`] read from the shard's state.
fn fresh_held_now(state: &ShardState) -> u64 {
  crate::vcs_store::chunk_windows(&state.vcs_stores)
    .map_or(0, crate::vcs_store::arena_windows::ChunkWindows::fresh_held)
}

/// Format: the status counter of the most bytes one borrow of the shard's state freed into the frees the arena holds
/// for the committed image ([`note_borrow_held`]).
pub(crate) const IMAGE_HELD_BORROW_MOST: &str = "vcs_store.image.held_borrow_most_bytes";

/// Notes what one borrow of the shard's state, at `site`, freed into the frees the content arena holds for the
/// committed image, `before` bytes when it began (main's 57k at 1361cd1b6, 2026-11-27 18:27: each run's held peak was
/// reached inside one borrow, 190 to 290 MB, which no look at a borrow's close can bound). The most any borrow freed
/// is counted ([`IMAGE_HELD_BORROW_MOST`]), and each doubling of it past a copy slice logged with the borrow's site,
/// so the borrow that frees without bound is named. One subtraction a borrow, none past it where nothing was freed.
pub(crate) fn note_borrow_held(
  state: &mut ShardState,
  before: BorrowArena,
  site: &'static std::panic::Location<'static>,
) {
  let after = held_now(state);
  if after == 0 {
    return;
  }
  note_held_at_borrow(state, after);
  let freed = after.saturating_sub(before.deferred);
  if freed == 0 {
    return;
  }
  let most = state
    .refusals
    .get(IMAGE_HELD_BORROW_MOST)
    .copied()
    .unwrap_or(0);
  if freed > most.saturating_mul(2) && freed > state.config.copy_slice_bytes() {
    // What the arena was at the borrow's two ends, and the process's memory, read only for a line: so a count past
    // what the arena could hold (main's 57k, 4,715,147,264 bytes in one borrow with 843 MB resident) shows whether
    // the arena held it, or the borrow began over another store (a lent chunk store's placeholder holds none).
    let now = BorrowArena::read(state);
    slates_machine::log_line!(
      "slates-server: partition {}: one borrow at {site} freed {freed} bytes into the frees held for the committed \
       image ({after} held now; the most one borrow freed before, {most}), {} of them slabs sealed since the latest \
       cut began; held before (the arena's deferred, for the cut, owed) {:?} and after {:?}; the arena before and \
       after: capacity \
       {} and {}, mapped {} and {}, allocations {} and {}; the process's footprint {:?}, resident {:?}",
      state.partition,
      now.fresh.saturating_sub(before.fresh),
      before.parts,
      now.parts,
      before.capacity,
      now.capacity,
      before.mapped,
      now.mapped,
      before.allocations,
      now.allocations,
      slates_machine::facts::Facts::footprint_now(),
      slates_machine::facts::Facts::resident_now(),
    );
  }
  state.count_max(IMAGE_HELD_BORROW_MOST, freed);
}

/// Format: the status counter of the most bytes held for the committed image at a borrow's end
/// ([`note_held_at_borrow`]).
pub(crate) const IMAGE_HELD_AT_BORROW_PEAK: &str = "vcs_store.image.held_at_borrow_peak_bytes";

/// `held` bytes held for the committed image at a borrow's end ([`note_borrow_held`]): the most counted
/// ([`IMAGE_HELD_AT_BORROW_PEAK`]), and at each doubling of it past a copy slice a line with the catch-up's state
/// (`Encoder::catch_up_reading`) and the time since the encoder last turned. Main's 57k of 2026-11-28, run 1: no drain
/// ran while held went from about 313 MB to 3.68 GB, so the drain's own line said nothing of why the cut in flight
/// was not turned; a borrow ends many times a turn. A line a doubling, so at most the bits of a byte count.
fn note_held_at_borrow(state: &mut ShardState, held: u64) {
  if held == 0 {
    return;
  }
  let floor = state.config.copy_slice_bytes();
  if state
    .image_encoder
    .held_log_due(crate::image_pages::HeldLine::Borrow, held, floor)
  {
    let peak = state
      .refusals
      .get(IMAGE_HELD_AT_BORROW_PEAK)
      .copied()
      .unwrap_or(0);
    let (catching_up, owed, since_begun, turns) = state.image_encoder.catch_up_reading();
    let idle_ns = slates_rt::futures::now_ns().saturating_sub(state.image_encoder.turned_ns());
    slates_machine::log_line!(
      "slates-server: partition {}: {held} bytes held for the committed image at a borrow's end (the most before, \
       {peak}): a catch-up running {catching_up}, a publication owed {owed}, the cut in flight begun {since_begun:?} \
       turns ago, {turns} turns run, the last {idle_ns} ns ago",
      state.partition
    );
  }
  if state.image_encoder.note_held_borrow_peak(held) {
    state.count_max(IMAGE_HELD_AT_BORROW_PEAK, held);
  }
}

/// The shard's content arena as a borrow of its state begins ([`note_borrow_held`]): its held frees, and what tells
/// whether it is the arena itself (its capacity, mapped bytes and allocations).
#[derive(Clone, Copy, Debug)]
pub(crate) struct BorrowArena {
  /// The frees held for the committed image ([`held_now`]).
  deferred: u64,
  /// Of all frees held so far, the bytes of slabs sealed since the latest cut began ([`fresh_held_now`]).
  fresh: u64,
  /// The held frees by where they are held ([`held_parts`]).
  parts: (u64, u64, u64),
  /// The arena's capacity.
  capacity: usize,
  /// Its mapped bytes.
  mapped: usize,
  /// Its allocations so far.
  allocations: u64,
}

impl BorrowArena {
  /// The shard's content arena now.
  pub(crate) fn read(state: &ShardState) -> Self {
    let arena = state.store.content.arena();
    let parts = held_parts(state);
    Self {
      deferred: parts.0.saturating_add(parts.1).saturating_add(parts.2),
      fresh: fresh_held_now(state),
      parts,
      capacity: arena.capacity(),
      mapped: arena.mapped_bytes(),
      allocations: arena.allocations(),
    }
  }
}

/// Format: the status counter of cuts begun because the shard went idle with changes waiting for a cut not yet due.
pub(crate) const IMAGE_IDLE_CUTS: &str = "vcs_store.image.idle_cuts";
/// Format: the status counter of cuts a sweep pass began because the changes waiting, with the arena's held frees, had
/// come to the cut's cost while nothing published (A-930's cadence, plan (a)).
pub(crate) const IMAGE_SWEEP_CUTS: &str = "vcs_store.image.sweep_cuts";
/// Format: the status counter of the most bytes the content arena held freed for the committed cut at a drain since
/// start (A-930's cadence: a deferred cut holds no more than it would cost, so this stays within a cut's cost and one
/// change's frees).
pub(crate) const IMAGE_HELD_PEAK: &str = "vcs_store.image.held_deferred_peak_bytes";
/// Format: the status counter of the longest a publication of the paged families was owed, in encoder turns.
pub(crate) const IMAGE_LONGEST_LAG: &str = "vcs_store.image.longest_lag_turns";
/// Format: the status counter of elective changes paused while a publication was owed past its bound.
pub(crate) const IMAGE_PAUSES: &str = "vcs_store.image.pauses";
/// Format: the status counter of pages split where a turn's read of them stopped at its cap (F2: a page a gap left).
pub(crate) const IMAGE_PAGES_SPLIT: &str = "vcs_store.image.pages_split";
/// Format: the status counter of the bytes those reads read and did not keep, read again in a later turn.
pub(crate) const IMAGE_SPLIT_DISCARDED_BYTES: &str = "vcs_store.image.split_discarded_bytes";
/// Format: the status counter of the most bytes one turn's splits read and did not keep: at most the read's cap (twice
/// the page size) and an entry, a turn splitting once at most.
pub(crate) const IMAGE_LONGEST_SPLIT_DISCARD: &str = "vcs_store.image.longest_split_discard_bytes";
/// Format: the status counter of the encoder's turns.
pub(crate) const IMAGE_TURNS: &str = "vcs_store.image.encode_turns";
/// Format: the status counter of the bytes the encoder's turns spent encoding, and reading by a split; never what they
/// copied from committed pieces ([`IMAGE_COPIED_BYTES`]).
pub(crate) const IMAGE_ENCODED_BYTES: &str = "vcs_store.image.encoded_bytes";
/// Format: the status counter of the bytes the encoder's turns copied from committed pieces into the pages appended to,
/// cut or split from them (A-930): spent, encoding none of them.
pub(crate) const IMAGE_COPIED_BYTES: &str = "vcs_store.image.copied_bytes";
/// Format: the status counter of the largest page size an encoder turn planned by (`ServerConfig::copy_slice_bytes`,
/// or a test's pin): what a page holds up to twice of.
pub(crate) const IMAGE_PAGE_BYTES: &str = "vcs_store.image.page_bytes";
/// Format: the status counters of the bytes the encoder's turns encoded, by family in `image_pages::Family::ALL`'s
/// order (goal 93, A-923: which family's pages a publication re-encodes).
pub(crate) const IMAGE_FAMILY_ENCODED_BYTES: [&str; crate::image_pages::Family::ALL.len()] = [
  "vcs_store.image.encoded_bytes.windows",
  "vcs_store.image.encoded_bytes.lists",
  "vcs_store.image.encoded_bytes.names",
  "vcs_store.image.encoded_bytes.aways",
  "vcs_store.image.encoded_bytes.region_holds",
  "vcs_store.image.encoded_bytes.landed",
];
/// Format: the status counter of the heap bytes the encoder's reads allocated beside the pages they encoded (goal 93,
/// main's ruling of 2026-11-25): the entries' buffer as it grew, and the entries' own buffers, against
/// [`IMAGE_ENCODED_BYTES`].
pub(crate) const IMAGE_READ_ALLOCATED_BYTES: &str = "vcs_store.image.read_allocated_bytes";
/// Format: the status counter of the most bytes one encoder turn encoded.
pub(crate) const IMAGE_LONGEST_TURN_BYTES: &str = "vcs_store.image.longest_turn_bytes";
/// Format: the status counter of the encoder's turns while paused.
pub(crate) const IMAGE_PAUSED_TURNS: &str = "vcs_store.image.paused_turns";
/// Format: the status counter of the bytes the encoder's turns encoded while paused.
pub(crate) const IMAGE_PAUSED_ENCODED_BYTES: &str = "vcs_store.image.paused_encoded_bytes";
/// Format: the status counter of the bytes, of those, of pages the never-paused changes first dirtied in the pause
/// (puts, bring-backs): under [`IMAGE_PAUSED_ENCODED_BYTES`] by a margin while the encoder outpaces them.
pub(crate) const IMAGE_PAUSED_IMPOSED_BYTES: &str = "vcs_store.image.paused_imposed_bytes";
/// Format: the status counter of catch-up tasks the runtime refused to start (the shard's sweep begins one again).
pub(crate) const IMAGE_CATCH_UP_REFUSED: &str = "vcs_store.image.catch_up_refused";
/// Format: the status counter of catch-up publications refused, each left owed for the shard's sweep to begin again.
pub(crate) const IMAGE_CATCH_UP_PUBLISH_REFUSED: &str = "vcs_store.image.catch_up_publish_refused";
/// Format: the status counter of owed publications the shard's sweep began a catch-up for again.
pub(crate) const IMAGE_CATCH_UP_RETRIED: &str = "vcs_store.image.catch_up_retried";

/// A catch-up's publication ([`image_catch_up`]): the shard's, through `verbs::publish_shard`; under a test, refused
/// first where `CATCH_UP_REFUSALS` says so.
fn catch_up_publication(state: &mut ShardState) -> Result<(), slates_vfs::VfsError> {
  #[cfg(test)]
  if CATCH_UP_REFUSALS.with(|refusals| {
    let left = refusals.get();
    refusals.set(left.saturating_sub(1));
    left > 0
  }) {
    return Err(slates_vfs::VfsError::RecoveryIncomplete);
  }
  // The catch-up's own publication asks for no cut: the next begins at its commit only once it is due (A-930's
  // cadence, plan (a)).
  crate::verbs::publish_shard_unasked(state).map(drop)
}

#[cfg(test)]
thread_local! {
  /// A test's count of catch-up publications to refuse on this shard's thread before the next goes through.
  pub(crate) static CATCH_UP_REFUSALS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The shard's sweep's look at an owed publication (A-870 piece 2; main 01a20182's ruling of 2026-11-23, no swallowed
/// error): where one is owed and no catch-up runs (its publication was refused, or its task could not be spawned), a
/// catch-up begun again, counted; a spawn refused again is counted and left for the next sweep. Whether one is owed, so
/// the sweep does not settle the shard while it is.
pub(crate) fn image_retry_owed(state: &mut ShardState) -> bool {
  // Changes waiting for a cut not yet due (A-930's cadence), taken first so the pass sees what no publication drained
  // (the arena's held frees with them): begun where they and the held frees have come to the cut's cost, or asked for
  // where the shard has settled idle, nothing allocated since the last pass's give-back; then owed, so the shard is
  // not settled until it is published. Before, a pass looked without taking the changes and saw nothing waiting, so a
  // push that published nothing held its frees until a ticket (main's 57k at 81950e77c: a held peak of 161,943,552
  // bytes, one idle cut a run).
  image_drain(state);
  if state.image_encoder.cut_is_in_flight() && !state.image_encoder.owed() {
    let _ = state.image_encoder.skipped();
  }
  let idle = state.image_encoder.deferred()
    && state.store.content.arena().allocations() == state.purge_seen_allocations;
  if idle {
    state.image_encoder.ask();
  }
  if state.image_encoder.can_begin() && image_begin_drained(state) {
    let _ = state.image_encoder.skipped();
    let kind = if idle {
      IMAGE_IDLE_CUTS
    } else {
      IMAGE_SWEEP_CUTS
    };
    state.count(kind, 1);
  }
  if !state.image_encoder.owed() {
    return false;
  }
  spawn_catch_up(state, Some(IMAGE_CATCH_UP_RETRIED));
  true
}

/// Takes every change since the encoder last looked into its dirty pages, and forgets them where they were kept (A-870
/// piece 2): the encoder is their one reader. Their coordinates: windows' handles, the content store's lists, names
/// and windows let go, homes' region holds and landed records.
pub(crate) fn image_drain(state: &mut ShardState) {
  drain_windows(state);
  drain_content(state);
  drain_homes(state);
  // What a deferred cut keeps in memory (A-930's cadence): the frees the arena holds for the committed cut.
  let held = held_now(state);
  state.image_encoder.hold(held);
  // Each doubling of the held peak said with the cadence's state (main's 57k of 2026-11-27: a 357,847,040-byte peak to
  // explain), a line a doubling, so at most the bits of a byte count.
  let floor = state.config.copy_slice_bytes();
  if state
    .image_encoder
    .held_log_due(crate::image_pages::HeldLine::Drain, held, floor)
  {
    let peak = state.refusals.get(IMAGE_HELD_PEAK).copied().unwrap_or(0);
    let (in_flight, dirty, cost, changed, held_now, due) = state.image_encoder.cadence_reading();
    slates_machine::log_line!(
      "slates-server: partition {}: {held_now} bytes held freed for the committed image (the peak was {peak}): cut in \
       flight {in_flight}, {dirty} pages dirty, the next cut costs {cost}, {changed} bytes changed, due {due}",
      state.partition
    );
  }
  if state.image_encoder.note_held_drain_peak(held) {
    state.count_max(IMAGE_HELD_PEAK, held);
  }
}

/// Begins an image cut where none is in flight and a page is dirty (F2): the changes taken first, so the cut is this
/// moment's; its pages frozen in their stores, so each reads as now until it is encoded, whatever changes after; its
/// generation in homes' tickets begun; the chunks the windows free held for it. Whether a cut is in flight after.
pub(crate) fn image_begin(state: &mut ShardState) -> bool {
  image_drain(state);
  image_begin_drained(state)
}

/// [`image_begin`] after [`image_drain`] has already run in the same exclusive borrow.
fn image_begin_drained(state: &mut ShardState) -> bool {
  if !state.image_encoder.can_begin() {
    return state.image_encoder.cut_is_in_flight();
  }
  let generation = crate::vcs_store::homes::cut_begun();
  let Some(pages) = state.image_encoder.begin(generation) else {
    return state.image_encoder.cut_is_in_flight();
  };
  state.count(IMAGE_CUTS, 1);
  if let Some(windows) = crate::vcs_store::chunk_windows_mut(&mut state.vcs_stores) {
    windows.begin_cut();
  }
  for (family, page) in pages {
    cut_page_frozen(state, family, (page.start, page.last()), true);
  }
  true
}

/// Freezes (`frozen`) or thaws a page of the cut in its family's store (F2).
fn cut_page_frozen(
  state: &mut ShardState,
  family: crate::image_pages::Family,
  range: (u64, u64),
  frozen: bool,
) {
  use crate::image_pages::Family;
  use crate::vcs_store::homes;
  let content = |family| match family {
    Family::Lists => Some(slates_vcs::CutFamily::Lists),
    Family::Names => Some(slates_vcs::CutFamily::Names),
    Family::Aways => Some(slates_vcs::CutFamily::Aways),
    _ => None,
  };
  match family {
    Family::Windows => {
      if let Some(windows) = crate::vcs_store::chunk_windows_mut(&mut state.vcs_stores) {
        if frozen {
          windows.freeze(range);
        } else {
          windows.thaw(range);
        }
      }
    }
    Family::RegionHolds | Family::Landed => {
      let family = if family == Family::Landed {
        homes::CutFamily::Landed
      } else {
        homes::CutFamily::RegionHolds
      };
      if frozen {
        homes::cut_freeze(family, range);
      } else {
        homes::cut_thaw(family, range);
      }
    }
    Family::Lists | Family::Names | Family::Aways => {
      if let (Some(store), Some(family)) = (state.vcs_stores.content_mut(), content(family)) {
        if frozen {
          store.freeze(family, range);
        } else {
          store.thaw(family, range);
        }
      }
    }
  }
}

/// The pre-images the stores kept since last asked (F2), counted: old values and absent markers apart, and the most
/// bytes copied between two turns.
fn count_cut_preimages(state: &mut ShardState) {
  let mut counts = crate::vcs_store::homes::take_cut_counts();
  if let Some(windows) = crate::vcs_store::chunk_windows_mut(&mut state.vcs_stores) {
    counts = counts.and(windows.take_cut_counts());
  }
  if let Some(content) = state.vcs_stores.content_mut() {
    counts = counts.and(content.take_cut_counts());
  }
  state.count(IMAGE_CUT_PREIMAGES_OLD, counts.old);
  state.count(IMAGE_CUT_PREIMAGES_ABSENT, counts.absent);
  state.count_max(IMAGE_LONGEST_CUT_STEP_BYTES, counts.bytes);
}

/// The cut's publication committed (F2): the chunks held for it freed, every store's pre-images dropped, any left
/// counted as a bug signal.
fn cut_ended(state: &mut ShardState) {
  count_cut_preimages(state);
  let mut left = crate::vcs_store::homes::cut_ended();
  if let Some(windows) = crate::vcs_store::chunk_windows_mut(&mut state.vcs_stores) {
    left = left.saturating_add(windows.end_cut());
  }
  if let Some(content) = state.vcs_stores.content_mut() {
    left = left.saturating_add(content.end_cut());
  }
  state.count(IMAGE_CUT_LEFT, u64::try_from(left).unwrap_or(u64::MAX));
}

/// One turn of the encoder (A-870 piece 2): a cut begun where none is in flight ([`image_begin`]), then its pages
/// re-encoded as at its moment, at most the page size spent (and the one page crossing it), each thawed once encoded;
/// counted.
pub(crate) fn image_turn(state: &mut ShardState) -> crate::image_pages::Turned {
  image_turn_inner(state, true)
}

/// Shared body of [`image_turn`] and [`image_catch_up_step_inner`], draining pending store changes only when `drain` is
/// true.
fn image_turn_inner(state: &mut ShardState, drain: bool) -> crate::image_pages::Turned {
  let _in_flight = if drain {
    image_begin(state)
  } else {
    image_begin_drained(state)
  };
  count_cut_preimages(state);
  let limit = page_bytes(state);
  let mut encoder = core::mem::take(&mut state.image_encoder);
  let mut encoded = Vec::new();
  let turned = encoder.turn(
    (limit, limit),
    (
      &|family, range, cap, out| family_entries(state, family, (range, Some(cap)), out),
      &entry_coordinate,
    ),
    &mut encoded,
  );
  encoder.note_turned(slates_rt::futures::now_ns());
  state.image_encoder = encoder;
  for (family, page) in encoded {
    cut_page_frozen(state, family, (page.start, page.last()), false);
  }
  state.count(IMAGE_TURNS, 1);
  state.count(
    IMAGE_ENCODED_BYTES,
    turned.bytes.saturating_sub(turned.copied),
  );
  state.count(IMAGE_COPIED_BYTES, turned.copied);
  state.count_max(IMAGE_PAGE_BYTES, u64::try_from(limit).unwrap_or(u64::MAX));
  for (name, bytes) in IMAGE_FAMILY_ENCODED_BYTES
    .iter()
    .zip(turned.encoded_by_family)
  {
    state.count(name, bytes);
  }
  state.count(IMAGE_READ_ALLOCATED_BYTES, turned.allocated);
  state.count_max(IMAGE_LONGEST_TURN_BYTES, turned.bytes);
  state.count(IMAGE_PAGES_SPLIT, turned.split);
  state.count(IMAGE_SPLIT_DISCARDED_BYTES, turned.discarded);
  state.count_max(IMAGE_LONGEST_SPLIT_DISCARD, turned.discarded);
  if turned.paused {
    // The progress rule's assumption, measured (main 01a20182, 2026-11-23): while paused, the encoder's bytes a turn
    // against the never-paused changes' bytes it encoded (the pages they first dirtied in the pause).
    state.count(IMAGE_PAUSED_TURNS, 1);
    state.count(IMAGE_PAUSED_ENCODED_BYTES, turned.bytes);
    state.count(IMAGE_PAUSED_IMPOSED_BYTES, turned.imposed);
  }
  turned
}

/// Whether the content store's elective changes (a let-go) wait now (A-870 piece 2, main's progress rule): a
/// publication of the paged families owed past its bound of turns. Counted each time one waits.
pub(crate) fn image_paused(state: &mut ShardState) -> bool {
  let paused = state.image_encoder.paused();
  if paused {
    state.count(IMAGE_PAUSES, 1);
  }
  paused
}

/// Waits while the content store's elective changes pause ([`image_paused`]), ready at once where they do not: woken by
/// the publication that carries the encoder's cut (`Encoder::committed`), never by a timer. Ready where the shard's state
/// is gone, so a task waiting ends with it.
pub(crate) fn image_resumed() -> impl core::future::Future<Output = ()> {
  core::future::poll_fn(|cx| {
    let waits = crate::state::with_state_counted(|state| {
      let paused = image_paused(state);
      if paused {
        state.image_encoder.wait(cx.waker());
      }
      paused
    });
    if waits == Some(true) {
      core::task::Poll::Pending
    } else {
      core::task::Poll::Ready(())
    }
  })
}

/// What a delta removes of the paged families (A-870 piece 2): the encoder's cut's pages of no entry now, and the pieces
/// an image before A-870 kept one an entry; nothing where a change is not yet encoded. Whether it carries the cut, whose
/// pages it puts borrowed from the encoder as it encodes ([`paged_cut`]).
fn image_cut(state: &ShardState, removed: &mut Vec<PieceKey>) -> bool {
  let Some(cut) = state.image_encoder.cut() else {
    return false;
  };
  removed.extend(
    cut
      .filter(|(_, bytes)| bytes.is_none())
      .map(|((family, page), _)| page_key(family, page)),
  );
  removed.extend(state.published_held.legacy.iter().copied());
  true
}

/// The encoder of a recovered image's held `pieces` (A-870 piece 2): its pages, the committed cut.
pub(crate) fn image_encoder_of(
  pieces: &[slates_vfs::recover::HeldPiece],
) -> crate::image_pages::Encoder {
  crate::image_pages::Encoder::restored(
    pieces
      .iter()
      .filter_map(|piece| Some((page_of_key(&piece.key)?, piece.bytes.clone())))
      .collect(),
  )
}

/// Adopts what a committed publication carried of the held pieces (A-270): `whole` as the published whole pieces, each
/// live copy's slots as published (every copy's after a checkpoint, `everything`; the marked ones' after a delta), the
/// slot floor raised past them, and the tracked maps' marks cleared.
pub(crate) fn held_committed(
  state: &mut ShardState,
  whole: BTreeMap<PieceKey, Vec<u8>>,
  everything: bool,
) {
  state.published_held.whole = whole;
  if everything {
    state.published_held.live = state
      .live
      .held
      .iter()
      .map(|(object, held)| (*object, held.slots()))
      .collect();
  } else {
    let changed: Vec<ObjectId> = state.live.held.changed().iter().copied().collect();
    for object in changed {
      match state
        .live
        .held
        .get(&object)
        .map(crate::live_ship::Held::slots)
      {
        Some(slots) => {
          state.published_held.live.insert(object, slots);
        }
        None => {
          state.published_held.live.remove(&object);
        }
      }
    }
  }
  let floor = state
    .published_held
    .live
    .values()
    .map(|(_, end)| *end)
    .fold(state.live.slot_floor, u64::max);
  state.live.slot_floor = floor;
  registers_committed(state, everything);
  // What the publication carried of the content hold, its every change or, a checkpoint, all of it (A-376).
  state.held_content.clear_changes();
  state.holder_records.clear_changed();
  state.live.held.clear_changed();
  state.merge.checkpoints_changed.clear();
  state.state_logs.clear_changed();
  // The content store's and homes' changes are the encoder's (`image_drain`), and their tickets durable with its cut
  // (`image_committed`, A-870 piece 2).
}

/// Adopts what a committed publication carried of the held registers (A-367): each register's published positions as
/// they now are — every register's after a checkpoint (`everything`), the marked ones' after a delta — and each marked
/// acceptor's changes forgotten, since the publication carried them. A delta is made and committed in one turn
/// (`verbs::publish_shard`), so nothing changes between what it carried and this.
fn registers_committed(state: &mut ShardState, everything: bool) {
  let objects: Vec<ObjectId> = if everything {
    state.published_held.registers.clear();
    state.holder_records.keys().copied().collect()
  } else {
    state.holder_records.changed().iter().copied().collect()
  };
  for object in objects {
    let Some(acceptor) = state.holder_records.get_mut(&object) else {
      state.published_held.registers.remove(&object);
      continue;
    };
    let covered = acceptor.changes().filter(|changes| {
      !everything
        && changes_cover(
          acceptor,
          changes,
          state.published_held.registers.get(&object),
        )
    });
    match covered {
      Some(changes) => {
        let published = state.published_held.registers.entry(object).or_default();
        for written in &changes.written {
          if acceptor.position(written.0, written.1).is_some() {
            published.insert(*written);
          } else {
            published.remove(written);
          }
        }
        for dropped in &changes.dropped {
          published.remove(dropped);
        }
      }
      None => {
        let positions = acceptor
          .positions()
          .map(|(position, sequence, ..)| (position, sequence))
          .collect();
        state.published_held.registers.insert(object, positions);
      }
    }
    acceptor.clear_changes();
  }
}

/// The whole pieces of a checkpoint about to stream, for [`held_committed`] once it commits.
pub(crate) fn whole_of(pieces: &[slates_vfs::recover::HeldPiece]) -> BTreeMap<PieceKey, Vec<u8>> {
  pieces
    .iter()
    .filter(|piece| split_key(&piece.key).0 == KIND_MIRRORED)
    .map(|piece| (piece.key, piece.bytes.clone()))
    .collect()
}

/// What a recovered image's held pieces say was published (A-270), so the journal's next delta is judged against it.
pub(crate) fn published_from(pieces: &[slates_vfs::recover::HeldPiece]) -> PublishedHeld {
  let mut live: BTreeMap<ObjectId, (u64, u64)> = BTreeMap::new();
  let mut registers: BTreeMap<ObjectId, std::collections::BTreeSet<(ObjectId, u64)>> =
    BTreeMap::new();
  for piece in pieces {
    let (kind, object, slot) = split_key(&piece.key);
    if kind == KIND_LIVE_ENTRY {
      let slots = live.entry(ObjectId(object)).or_insert((slot, slot));
      slots.0 = slots.0.min(slot);
      slots.1 = slots.1.max(slot.saturating_add(1));
    }
    // A held register's positions are its own object's (`fleet::hold_checked_record` accepts into the acceptor of the
    // record's object), so each published position is listed under its object (A-367).
    if kind == KIND_REGISTER_POSITION {
      registers
        .entry(ObjectId(object))
        .or_default()
        .insert((ObjectId(object), slot));
    }
  }
  PublishedHeld {
    whole: whole_of(pieces),
    live,
    registers,
    legacy: pieces
      .iter()
      .filter(|piece| is_paged_entry_kind(split_key(&piece.key).0))
      .map(|piece| piece.key)
      .collect(),
  }
}

/// A recovered held image, split: the content hold's own image, and the held registers to rebuild.
pub(crate) struct RecoveredHeld {
  /// The content hold's image (`ContentHold::claim_image` reads it).
  pub(crate) content: Vec<u8>,
  registers: Vec<HeldRegister>,
  mirrored: Vec<Vec<u8>>,
  live: Vec<crate::live_ship::HeldLive>,
  /// The live logs this shard shipped as their owner, each kept piece by volume (A-344).
  owned: Vec<([u8; 16], crate::live_ship::OwnedLive)>,
  /// The durable checkpoints of replicas this holder kept, by green (A-404).
  checkpoints: Vec<(ObjectId, crate::merge_service::HeldCheckpoint)>,
  /// The repository windows kept as chunks of the shard's chunk store, each piece by handle (A-727 slice a3).
  pub(crate) windows: Vec<(u64, Vec<u8>)>,
  /// The repository content store's lists, each by identity with its bytes (a3b).
  pub(crate) lists: Vec<(slates_vcs::ContentId, Vec<u8>)>,
  /// The repository content store's names: an object's identity, then its root (a3b).
  pub(crate) names: Vec<(slates_vcs::ContentId, slates_vcs::ContentId)>,
  /// The windows and objects the shard held for the region (A-724 piece 8c).
  pub(crate) region_holds: Vec<(slates_vcs::ContentId, Vec<slates_cluster::homes::HomeOwner>)>,
  /// The repository content store's windows let go, each at its let-go number with its length (A-767 C1 step 2b;
  /// A-923).
  pub(crate) aways: Vec<(slates_vcs::AwayAt, u64)>,
  /// The windows let go the image carried in the form before A-923, with no let-go number ([`KIND_VCS_AWAY_RETIRED`]),
  /// each with its length, in the image's order: numbered at the restore.
  pub(crate) aways_unnumbered: Vec<(slates_vcs::ContentId, u64)>,
  /// Where the windows landed packs carried lie on the node's store, as this shard's homes recorded (goal 93 item 2b(b)).
  pub(crate) landed: Vec<(slates_vcs::ContentId, crate::vcs_store::homes::Landed)>,
  /// The state-log parts this shard owed some candidate as their logs' owner, each by register and position, in key
  /// order (A-921's second mode).
  owed: Vec<(ObjectId, u64, Vec<u8>)>,
  /// The state logs' committed floors this shard kept as their owner (A-919 (C)), by register.
  floors: Vec<(ObjectId, slates_db::register::CommittedFloor)>,
}

/// Why a recovered image's held pieces were refused (A-270): never read as less than was held, since a holder that
/// cannot restore what it acknowledged must not serve as though it had.
#[derive(Debug)]
pub(crate) enum HeldRefused {
  /// A piece's bytes did not decode.
  Wire(slates_wire::WireError),
  /// A piece of a kind this build does not cut.
  UnknownKind(u8),
  /// A live entry with no head piece for its copy.
  EntryWithoutHead([u8; 16]),
  /// A live copy whose entries do not run on from its first slot without a gap.
  SlotGap([u8; 16]),
  /// A held register's position with no head piece for its register (A-367).
  PositionWithoutHead([u8; 16]),
  /// The content hold's pieces do not make its image (A-376).
  Content(slates_cluster::content::HoldImageError),
  /// A replica checkpoint's piece did not decode (A-404).
  Checkpoint([u8; 16]),
  /// A piece of a kind this build retired and reads no more (A-727 (d1a): a region hold without its owners).
  Retired(u8),
  /// An owed state-log part whose bytes are no state log's record, or not its register's (A-921's second mode).
  OwedPart([u8; 16]),
  /// A state log's committed floor whose bytes are no floor's, that lies at or above a part still owed, or that the
  /// log's lowest part owed does not continue (A-919 (C)): the log's parts and its floor disagree on what was let go.
  Floor([u8; 16]),
  /// Owed state-log parts past what the owner's bound lets it hold (A-921's second mode, `state_log::restorable`): their
  /// bytes past the largest share one operation holds, and the bound.
  OwedPastBound {
    /// The parts' bytes less the largest share one operation's identity holds.
    bytes: usize,
    /// The bound (`state_log::bound`).
    bound: usize,
  },
}

impl std::fmt::Display for HeldRefused {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      HeldRefused::Wire(error) => write!(f, "a held piece did not decode: {error:?}"),
      HeldRefused::UnknownKind(kind) => write!(f, "a held piece of unknown kind {kind}"),
      HeldRefused::EntryWithoutHead(object) => {
        write!(f, "a live entry of {object:02x?} with no head piece")
      }
      HeldRefused::SlotGap(object) => {
        write!(f, "the live copy of {object:02x?} has a gap in its entries")
      }
      HeldRefused::Content(refused) => {
        write!(
          f,
          "the content hold's pieces do not make its image: {refused:?}"
        )
      }
      HeldRefused::PositionWithoutHead(object) => {
        write!(
          f,
          "a held register position of {object:02x?} with no head piece"
        )
      }
      HeldRefused::Checkpoint(object) => {
        write!(f, "the replica checkpoint of {object:02x?} did not decode")
      }
      HeldRefused::OwedPart(register) => {
        write!(
          f,
          "an owed state-log part of {register:02x?} is not its log's record"
        )
      }
      HeldRefused::Floor(register) => {
        write!(
          f,
          "the committed floor of {register:02x?} is no floor, or disagrees with the log's parts owed"
        )
      }
      HeldRefused::OwedPastBound { bytes, bound } => write!(
        f,
        "owed state-log parts of {bytes} bytes past one operation's share, at or past the owner's bound of {bound}"
      ),
      HeldRefused::Retired(kind) => write!(
        f,
        "a held piece of retired kind {kind} (a region hold without its owners, before A-727 (d1a)): this build reads \
         it no more"
      ),
    }
  }
}

impl From<slates_wire::WireError> for HeldRefused {
  fn from(error: slates_wire::WireError) -> Self {
    HeldRefused::Wire(error)
  }
}

/// Test support (A-727 (d1a)): a region hold of `identity` in the retired ownerless kind, as an image before A-727 (d1a)
/// kept it.
#[cfg(test)]
pub(crate) fn retired_region_hold_piece(
  identity: &slates_vcs::ContentId,
) -> slates_vfs::recover::HeldPiece {
  slates_vfs::recover::HeldPiece {
    key: vcs_node_key(KIND_VCS_REGION_HOLD_RETIRED, identity),
    bytes: identity.0.to_vec(),
  }
}

/// Test support (A-870 piece 2's oracle): every paged family's entries the shard holds now, read from its maps (never
/// the encoder), each as (key, bytes), in key order.
#[cfg(test)]
pub(crate) fn paged_entries_now(state: &ShardState) -> Vec<(PieceKey, Vec<u8>)> {
  let mut entries: Vec<(PieceKey, Vec<u8>)> = paged_entries_placed(state)
    .into_iter()
    .map(|(_, _, key, bytes)| (key, bytes))
    .collect();
  entries.sort();
  entries
}

/// Test support (F2's oracle): the paged families' entries the shard holds now, whatever a cut froze, each with its
/// family and coordinate (which page it lies in), its key and bytes.
#[cfg(test)]
pub(crate) fn paged_entries_placed(
  state: &ShardState,
) -> Vec<(crate::image_pages::Family, u64, PieceKey, Vec<u8>)> {
  crate::image_pages::Family::ALL
    .into_iter()
    .flat_map(|family| {
      let mut entries = Vec::new();
      family_entries(state, family, ((0, u64::MAX), None), &mut entries);
      entries
        .into_iter()
        .map(move |(coordinate, key, bytes)| (family, coordinate, key, bytes.to_vec()))
    })
    .collect()
}

/// Test support (A-923's restart reds): the shard's image written as one before A-923 would be, from its next
/// publication: every page of the Aways family dirtied and each away written in the old form ([`AWAYS_BEFORE_A923`]),
/// until the shard's thread ends. The aways it holds now.
#[cfg(test)]
pub(crate) fn write_aways_before_a923(state: &mut ShardState) -> usize {
  AWAYS_BEFORE_A923.with(|before| before.set(true));
  let numbers: Vec<u64> = state
    .vcs_stores
    .content()
    .map(|content| content.aways().map(|(at, _)| at.number).collect())
    .unwrap_or_default();
  state
    .image_encoder
    .mark(crate::image_pages::Family::Aways, numbers.iter().copied());
  numbers.len()
}

/// Test support (A-923): the entries of the form before A-923 among a paged family's `entries`.
#[cfg(test)]
pub(crate) fn aways_before_a923_among(entries: &[(PieceKey, Vec<u8>)]) -> usize {
  entries
    .iter()
    .filter(|(key, _)| split_key(key).0 == KIND_VCS_AWAY_RETIRED)
    .count()
}

/// Test support (F2): the windows let go among a paged family's `entries`, by identity.
#[cfg(test)]
pub(crate) fn aways_among(entries: &[(PieceKey, Vec<u8>)]) -> Vec<slates_vcs::ContentId> {
  entries
    .iter()
    .filter(|(key, _)| split_key(key).0 == KIND_VCS_AWAY)
    .filter_map(|(_, bytes)| {
      let identity: [u8; slates_vcs::content::IDENTITY_BYTES] = bytes
        .get(..slates_vcs::content::IDENTITY_BYTES)?
        .try_into()
        .ok()?;
      Some(slates_vcs::ContentId(identity))
    })
    .collect()
}

/// Test support (A-870 piece 2's oracle): the paged families' entries an image's `pieces` carry, each as (key, bytes),
/// in key order; none from a page that does not decode, which a comparison then sees missing.
#[cfg(test)]
pub(crate) fn paged_entries_of(
  pieces: &[slates_vfs::recover::HeldPiece],
) -> Vec<(PieceKey, Vec<u8>)> {
  let mut entries: Vec<(PieceKey, Vec<u8>)> = pieces
    .iter()
    .filter(|piece| split_key(&piece.key).0 == KIND_VCS_PAGE)
    .filter_map(|piece| crate::image_pages::decode_page(&piece.bytes))
    .flatten()
    .collect();
  entries.sort();
  entries
}

/// Test support (A-870 piece 1): the page pieces among `image`, their count and their bytes.
#[cfg(test)]
pub(crate) fn page_pieces_of(image: &[slates_vfs::recover::HeldPiece]) -> (usize, usize) {
  image
    .iter()
    .filter(|piece| split_key(&piece.key).0 == KIND_VCS_PAGE)
    .fold((0, 0), |(count, bytes), piece| {
      (count + 1, bytes + piece.bytes.len())
    })
}

/// Test support (A-870 piece 1): the page size the shard's encoder plans by now ([`page_bytes`]).
#[cfg(test)]
pub(crate) fn image_page_bytes(state: &ShardState) -> usize {
  page_bytes(state)
}

/// Test support (A-870 piece 2's oracle): the windows among `entries` and the blocks their chunks lie in.
#[cfg(test)]
pub(crate) fn window_blocks(
  entries: &[(PieceKey, Vec<u8>)],
) -> Vec<(slates_vcs::ContentId, u16, u64, u64)> {
  entries
    .iter()
    .filter(|(key, _)| split_key(key).0 == KIND_VCS_WINDOW)
    .filter_map(|(_, bytes)| crate::vcs_store::arena_windows::piece_block(bytes))
    .collect()
}

/// A content hold's pieces by kind (A-376): its chunks', its manifests' and its stages' bytes.
type PiecesByKind = (Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Vec<u8>>);

/// `pieces` with each paged family's page replaced by its entries, each the piece it would be alone, in key order (A-870
/// piece 1): what an image holds whatever pages carry it, as a test compares one image with another. A page that does
/// not decode is kept as it is, so a comparison sees it differ.
pub(crate) fn expanded(
  pieces: &[slates_vfs::recover::HeldPiece],
) -> Vec<slates_vfs::recover::HeldPiece> {
  let mut out: Vec<slates_vfs::recover::HeldPiece> = Vec::new();
  for piece in pieces {
    match (
      split_key(&piece.key).0,
      crate::image_pages::decode_page(&piece.bytes),
    ) {
      (KIND_VCS_PAGE, Some(entries)) => out.extend(
        entries
          .into_iter()
          .map(|(key, bytes)| slates_vfs::recover::HeldPiece { key, bytes }),
      ),
      _ => out.push(piece.clone()),
    }
  }
  out.sort_by_key(|piece| piece.key);
  out
}

/// Reads one entry of a paged family (A-870 piece 1), a piece of `kind` at `slot` with `bytes`, into `held`: alone, as
/// an image before A-870 carried it, or from a page. False for a kind of no paged family.
fn absorb_paged_entry(
  held: &mut RecoveredHeld,
  (kind, slot): (u8, u64),
  bytes: &[u8],
) -> Result<bool, HeldRefused> {
  match kind {
    KIND_VCS_WINDOW => held.windows.push((slot, bytes.to_vec())),
    KIND_VCS_LIST => {
      let (identity, bytes) = bytes
        .split_at_checked(slates_vcs::content::IDENTITY_BYTES)
        .ok_or(HeldRefused::UnknownKind(kind))?;
      let identity =
        slates_vcs::ContentId::from_slice(identity).ok_or(HeldRefused::UnknownKind(kind))?;
      held.lists.push((identity, bytes.to_vec()));
    }
    KIND_VCS_NAME => {
      let (identity, root) = bytes
        .split_at_checked(slates_vcs::content::IDENTITY_BYTES)
        .ok_or(HeldRefused::UnknownKind(kind))?;
      let identity =
        slates_vcs::ContentId::from_slice(identity).ok_or(HeldRefused::UnknownKind(kind))?;
      let root = slates_vcs::ContentId::from_slice(root).ok_or(HeldRefused::UnknownKind(kind))?;
      held.names.push((identity, root));
    }
    KIND_VCS_LANDED_AT => {
      let (identity, at) = bytes
        .split_at_checked(slates_vcs::content::IDENTITY_BYTES)
        .ok_or(HeldRefused::UnknownKind(kind))?;
      let identity =
        slates_vcs::ContentId::from_slice(identity).ok_or(HeldRefused::UnknownKind(kind))?;
      let at =
        crate::vcs_store::homes::LandedAt::from_bytes(at).ok_or(HeldRefused::UnknownKind(kind))?;
      held
        .landed
        .push((identity, crate::vcs_store::homes::Landed::Pack(at)));
    }
    KIND_VCS_LANDED_HG => {
      let (identity, hg) = bytes
        .split_at_checked(slates_vcs::content::IDENTITY_BYTES)
        .ok_or(HeldRefused::UnknownKind(kind))?;
      let identity =
        slates_vcs::ContentId::from_slice(identity).ok_or(HeldRefused::UnknownKind(kind))?;
      let hg =
        crate::vcs_store::homes::HgLanded::from_bytes(hg).ok_or(HeldRefused::UnknownKind(kind))?;
      held
        .landed
        .push((identity, crate::vcs_store::homes::Landed::Hg(hg)));
    }
    KIND_VCS_REGION_HOLD => {
      let (identity, mut rest) = bytes
        .split_at_checked(slates_vcs::content::IDENTITY_BYTES)
        .ok_or(HeldRefused::UnknownKind(kind))?;
      let identity =
        slates_vcs::ContentId::from_slice(identity).ok_or(HeldRefused::UnknownKind(kind))?;
      let mut owners = Vec::new();
      while !rest.is_empty() {
        let (owner, after) = slates_cluster::homes::HomeOwner::decode_from(rest)
          .map_err(|_| HeldRefused::UnknownKind(kind))?;
        owners.push(owner);
        rest = after;
      }
      if owners.is_empty() {
        return Err(HeldRefused::UnknownKind(kind));
      }
      held.region_holds.push((identity, owners));
    }
    KIND_VCS_REGION_HOLD_RETIRED => return Err(HeldRefused::Retired(kind)),
    KIND_VCS_AWAY => {
      let (identity, rest) = bytes
        .split_at_checked(slates_vcs::content::IDENTITY_BYTES)
        .ok_or(HeldRefused::UnknownKind(kind))?;
      let identity =
        slates_vcs::ContentId::from_slice(identity).ok_or(HeldRefused::UnknownKind(kind))?;
      let (len, number) = rest
        .split_at_checked(size_of::<u64>())
        .ok_or(HeldRefused::UnknownKind(kind))?;
      let len =
        <[u8; size_of::<u64>()]>::try_from(len).map_err(|_| HeldRefused::UnknownKind(kind))?;
      let number =
        <[u8; size_of::<u64>()]>::try_from(number).map_err(|_| HeldRefused::UnknownKind(kind))?;
      held.aways.push((
        slates_vcs::AwayAt {
          number: u64::from_le_bytes(number),
          identity,
        },
        u64::from_le_bytes(len),
      ));
    }
    // A window let go in the form before A-923: taken back and numbered at the restore (a migration).
    KIND_VCS_AWAY_RETIRED => {
      let (identity, len) = bytes
        .split_at_checked(slates_vcs::content::IDENTITY_BYTES)
        .ok_or(HeldRefused::UnknownKind(kind))?;
      let identity =
        slates_vcs::ContentId::from_slice(identity).ok_or(HeldRefused::UnknownKind(kind))?;
      let len =
        <[u8; size_of::<u64>()]>::try_from(len).map_err(|_| HeldRefused::UnknownKind(kind))?;
      held
        .aways_unnumbered
        .push((identity, u64::from_le_bytes(len)));
    }
    _ => return Ok(false),
  }
  Ok(true)
}

/// Splits a recovered image's held pieces (A-270), each live copy joined from its head and its entries in slot order.
/// No pieces hold nothing; pieces that do not decode, or that leave a copy's entries short, are refused.
pub(crate) fn split_held(
  pieces: &[slates_vfs::recover::HeldPiece],
) -> Result<RecoveredHeld, HeldRefused> {
  let mut held = RecoveredHeld {
    content: Vec::new(),
    registers: Vec::new(),
    mirrored: Vec::new(),
    live: Vec::new(),
    owned: Vec::new(),
    checkpoints: Vec::new(),
    windows: Vec::new(),
    lists: Vec::new(),
    names: Vec::new(),
    region_holds: Vec::new(),
    aways: Vec::new(),
    aways_unnumbered: Vec::new(),
    landed: Vec::new(),
    owed: Vec::new(),
    floors: Vec::new(),
  };
  let mut heads: BTreeMap<[u8; 16], crate::live_ship::HeldLive> = BTreeMap::new();
  let mut entries: BTreeMap<[u8; 16], Vec<(u64, Vec<u8>)>> = BTreeMap::new();
  let mut positions: BTreeMap<[u8; 16], Vec<slates_db::register::PersistedPosition>> =
    BTreeMap::new();
  // The content hold's chunk, manifest and stage pieces (A-376), put back into its image once all are read.
  let mut content: PiecesByKind = Default::default();
  for piece in pieces {
    let (kind, object, slot) = split_key(&piece.key);
    match kind {
      KIND_CONTENT_CHUNK => content.0.push(piece.bytes.clone()),
      KIND_CONTENT_MANIFEST => content.1.push(piece.bytes.clone()),
      KIND_CONTENT_STAGE => content.2.push(piece.bytes.clone()),
      KIND_MIRRORED => held.mirrored = Vec::<Vec<u8>>::from_bytes(&piece.bytes)?,
      KIND_REGISTER => held.registers.push(HeldRegister::from_bytes(&piece.bytes)?),
      KIND_REGISTER_POSITION => {
        let position = HeldPosition::from_bytes(&piece.bytes)?;
        positions
          .entry(object)
          .or_default()
          .push(slates_db::register::PersistedPosition {
            object,
            sequence: slot,
            epoch: position.epoch,
            value: position.value,
          });
      }
      KIND_LIVE_HEAD => {
        heads.insert(
          object,
          crate::live_ship::HeldLive::from_bytes(&piece.bytes)?,
        );
      }
      KIND_LIVE_ENTRY => entries
        .entry(object)
        .or_default()
        .push((slot, piece.bytes.clone())),
      KIND_LIVE_OWNED => held.owned.push((
        object,
        crate::live_ship::OwnedLive::from_bytes(&piece.bytes)?,
      )),
      KIND_OWED_PART => {
        let register = ObjectId(object);
        let owned = crate::state_log::record_of(&piece.bytes)
          .is_some_and(|part| part.log_name().register() == register && part.to == slot);
        if !owned {
          return Err(HeldRefused::OwedPart(object));
        }
        held.owed.push((register, slot, piece.bytes.clone()));
      }
      KIND_LOG_FLOOR => {
        let floor = floor_of_piece(&piece.bytes)
          .filter(|_| slot == 0)
          .ok_or(HeldRefused::Floor(object))?;
        held.floors.push((ObjectId(object), floor));
      }
      KIND_REPLICA_CHECKPOINT => held.checkpoints.push((
        ObjectId(object),
        crate::merge_service::HeldCheckpoint::from_piece(&piece.bytes)
          .ok_or(HeldRefused::Checkpoint(object))?,
      )),
      // A paged family's page (A-870 piece 1): each entry read as the piece of its own kind it would be alone.
      KIND_VCS_PAGE => {
        let entries =
          crate::image_pages::decode_page(&piece.bytes).ok_or(HeldRefused::UnknownKind(kind))?;
        for (key, bytes) in entries {
          let (kind, _, slot) = split_key(&key);
          if !absorb_paged_entry(&mut held, (kind, slot), &bytes)? {
            return Err(HeldRefused::UnknownKind(kind));
          }
        }
      }
      // A region hold without its owners, retired by A-727 (d1a): refused typed, never read as a hold of no owner.
      KIND_VCS_REGION_HOLD_RETIRED => return Err(HeldRefused::Retired(kind)),
      kind if is_paged_entry_kind(kind) => {
        absorb_paged_entry(&mut held, (kind, slot), &piece.bytes)?;
      }
      other => return Err(HeldRefused::UnknownKind(other)),
    }
  }
  join_positions(&mut held.registers, positions)?;
  held.content =
    slates_cluster::content::ContentHold::image_from_pieces(&content.0, &content.1, &content.2)
      .map_err(HeldRefused::Content)?;
  if let Some(object) = entries.keys().find(|object| !heads.contains_key(*object)) {
    return Err(HeldRefused::EntryWithoutHead(*object));
  }
  for (object, head) in heads {
    let copy_entries = entries.remove(&object).unwrap_or_default();
    let runs_on = copy_entries.iter().enumerate().all(|(index, (slot, _))| {
      u64::try_from(index)
        .ok()
        .and_then(|index| head.first().checked_add(index))
        == Some(*slot)
    });
    if !runs_on || head.object() != object {
      return Err(HeldRefused::SlotGap(object));
    }
    held
      .live
      .push(head.with_entries(copy_entries.into_iter().map(|(_, bytes)| bytes).collect()));
  }
  Ok(held)
}

/// Puts each held register's positions back beside its head (A-367), in sequence order, as `Acceptor::to_persisted`
/// lists them; a position whose register has no head piece is refused, since the image would hold an accepted record
/// with no authority or fence to read it under.
fn join_positions(
  registers: &mut [HeldRegister],
  mut positions: BTreeMap<[u8; 16], Vec<slates_db::register::PersistedPosition>>,
) -> Result<(), HeldRefused> {
  for register in registers.iter_mut() {
    let mut own = positions.remove(&register.object).unwrap_or_default();
    own.sort_by_key(|position| position.sequence);
    register.acceptor.accepted = own;
  }
  match positions.keys().next() {
    Some(object) => Err(HeldRefused::PositionWithoutHead(*object)),
    None => Ok(()),
  }
}

/// Whether a recovered image's owed state-log parts are within what this shard's bound lets its owner hold (A-921's
/// second mode, `state_log::restorable`), refused typed where they are past it: checked before anything of the image is
/// restored.
pub(crate) fn owed_within_bound(
  state: &ShardState,
  held: &RecoveredHeld,
) -> Result<(), HeldRefused> {
  crate::state_log::restorable(&held.owed, crate::state_log::bound(state))
    .map_err(|(bytes, bound)| HeldRefused::OwedPastBound { bytes, bound })?;
  floors_agree(held)
}

/// Whether each committed floor a recovered image carries agrees with the log's parts still owed (A-919 (C)): every
/// part owed lies above the floor (each at or below it was let go), and the lowest continues from it (its `from` the
/// floor's position). Refused typed where not, before anything of the image is restored: a floor past the log's end
/// would witness positions never let go.
fn floors_agree(held: &RecoveredHeld) -> Result<(), HeldRefused> {
  for (register, floor) in &held.floors {
    let lowest = held
      .owed
      .iter()
      .filter(|(owed, ..)| owed == register)
      .min_by_key(|(_, position, _)| *position);
    let Some((_, position, value)) = lowest else {
      continue;
    };
    let continues =
      crate::state_log::record_of(value).is_some_and(|part| part.from == floor.position);
    if *position <= floor.position || !continues {
      return Err(HeldRefused::Floor(register.0));
    }
  }
  Ok(())
}

/// Rebuilds the held registers of a recovered image as `local`, each the acceptor it persisted
/// (`Acceptor::from_persisted`: its fence, accepted positions and moved-from owner); the count rebuilt.
pub(crate) fn restore_held_registers(
  state: &mut ShardState,
  local: HostId,
  mut held: RecoveredHeld,
) -> usize {
  let count = held.registers.len();
  crate::live_ship::restore_copies(state, std::mem::take(&mut held.live));
  crate::live_ship::restore_owned(state, std::mem::take(&mut held.owned));
  // The replica checkpoints (A-404): the image carries each, so none is owed to the next publication.
  state.merge.checkpoints = std::mem::take(&mut held.checkpoints).into_iter().collect();
  state.merge.checkpoints_changed.clear();
  // The state-log parts this shard owed as their logs' owner (A-921's second mode): each owed again to every candidate,
  // none of their acknowledgements known, so the record plane ships each once more. The image carries them, so none is
  // owed to the next publication.
  for (register, position, value) in std::mem::take(&mut held.owed) {
    state.state_logs.restore(register, position, value);
  }
  // Their committed floors (A-919 (C)), likewise carried by the image.
  for (register, floor) in std::mem::take(&mut held.floors) {
    state.state_logs.restore_floor(register, floor);
  }
  state.state_logs.clear_changed();
  // The mirror records, each the newest of its object as it was published. One that does not decode, or that the
  // register refuses, is counted: the image held it, and this holder no longer does.
  for bytes in &held.mirrored {
    let restored = slates_db::register::Record::decode(bytes)
      .ok()
      .is_some_and(|record| state.mirror_records.accept(record).is_ok());
    if !restored {
      state.count(MIRROR_RESTORE_REFUSED, 1);
    }
  }
  for register in held.registers {
    let object = ObjectId(register.object);
    // Kept changes from here on (A-367): the image it was rebuilt from carries each position it holds as its own piece,
    // so none is owed, and the next publication carries the ones it accepts or drops.
    let mut acceptor = Acceptor::from_persisted(local, register.acceptor).tracking_changes();
    acceptor.clear_changes();
    let owner = acceptor.owner();
    state.holder_records.insert(object, acceptor);
    // The routing view is not persisted, and every install reaches a held object only through it: the takeover's
    // resolve moves it to its successor, the authority reconcile raises it to the installed generation, and a page
    // lists and fences it. So the restored copy is routed to the owner its acceptor names, as accepting a record does.
    // Unrouted, a holder restarted warm answered a successor's page empty, leaving its copy unfenced, and refused the
    // successor's adoption `ForeignGeneration` every period
    // (`a_restored_holders_copy_moves_to_its_successor_and_accepts_its_adoption`).
    state.fleet.track_object_owner(object, owner);
  }
  count
}

/// The status count of mirror records a recovered held image carried that could not be held again.
/// Format: a refusal name in the daemon's status report.
const MIRROR_RESTORE_REFUSED: &str = "fleet.mirror.restore_refused";

#[cfg(test)]
mod floor_tests {
  use slates_db::catalog::{LogSpan, StateLog, StateLogRecord};
  use slates_db::register::{CommittedFloor, ObjectId};

  use super::{
    HeldRefused, floor_piece, floors_agree, held_image_unpaged, owed_part_changes, owed_part_piece,
    split_held,
  };

  /// A names log's part from `from` to `to` of one repository, with no changes, as its register value.
  fn part_value(from: u64, to: u64) -> (ObjectId, Vec<u8>) {
    let record = StateLogRecord {
      repository: slates_db::catalog::RepositoryId { bytes: [7; 16] },
      log: StateLog::Names,
      from,
      to,
      identity: slates_db::catalog::OperationIdentity { digest: [1; 32] },
      spans: Vec::new(),
      changes: Vec::new(),
    };
    let record = StateLogRecord {
      spans: vec![LogSpan {
        log: record.log_name(),
        from,
        to,
      }],
      ..record
    };
    (
      record.log_name().register(),
      crate::state_log::value_of(&record),
    )
  }

  /// Whether a recovered image of an owed part from `from` to `to` and a floor at `floor_at` is refused for its floor.
  fn refused_for_floor((from, to): (u64, u64), floor_at: u64) -> bool {
    let (register, value) = part_value(from, to);
    let floor = CommittedFloor {
      position: floor_at,
      digest: [3; 32],
    };
    let pieces = [
      owed_part_piece(register, to, &value),
      floor_piece(register, floor),
    ];
    let held = split_held(&pieces).expect("the pieces decode");
    matches!(floors_agree(&held), Err(HeldRefused::Floor(_)))
  }

  /// A-919 (C), hostile images: a floor the log's lowest owed part continues is kept; a floor at or above a part still
  /// owed (past the log's end as the owner let it go) or one that part does not continue is refused typed; and a floor
  /// piece whose bytes are not a floor's is refused as it is split.
  #[test]
  fn an_images_floor_that_disagrees_with_its_logs_owed_parts_is_refused() {
    assert!(
      !refused_for_floor((2, 3), 2),
      "a part from the floor continues it"
    );
    assert!(refused_for_floor((2, 3), 3), "a floor at a part still owed");
    assert!(refused_for_floor((2, 3), 9), "a floor past the log's end");
    assert!(
      refused_for_floor((4, 5), 2),
      "a part that does not continue the floor"
    );
    let (register, _) = part_value(0, 1);
    let mut short = floor_piece(
      register,
      CommittedFloor {
        position: 1,
        digest: [3; 32],
      },
    );
    short.bytes.pop();
    assert!(matches!(split_held(&[short]), Err(HeldRefused::Floor(_))));
  }

  /// The pieces `image` holds once `put` and `removed` (a committed publication's delta) are applied to it.
  fn applied(
    image: &[slates_vfs::recover::HeldPiece],
    (put, removed): (Vec<slates_vfs::recover::HeldPiece>, Vec<super::PieceKey>),
  ) -> Vec<slates_vfs::recover::HeldPiece> {
    let mut pieces: std::collections::BTreeMap<super::PieceKey, Vec<u8>> = image
      .iter()
      .map(|piece| (piece.key, piece.bytes.clone()))
      .collect();
    for key in removed {
      pieces.remove(&key);
    }
    for piece in put {
      pieces.insert(piece.key, piece.bytes);
    }
    pieces
      .into_iter()
      .map(|(key, bytes)| slates_vfs::recover::HeldPiece { key, bytes })
      .collect()
  }

  /// Whether a recovered `image` keeps position `position` of `register`'s log: its part still owed, or a floor at or
  /// above it, which a candidate's read is witnessed by (A-919 (C)).
  fn keeps(image: &[slates_vfs::recover::HeldPiece], register: ObjectId, position: u64) -> bool {
    let held = split_held(image).expect("the image decodes");
    floors_agree(&held).is_ok()
      && (held
        .owed
        .iter()
        .any(|(owed, at, _)| *owed == register && *at == position)
        || held
          .floors
          .iter()
          .any(|(floored, floor)| *floored == register && floor.position >= position))
  }

  /// A-919 (C), main 01a20182's guard-then-apply (crash at every step): an owner lets a part go, and its shard crashes
  /// either before the publication carrying the let-go commits or after. Do: on a shard, hold a log's two parts and
  /// take the image a committed checkpoint carries; let the first go once every candidate holds it; restore the image
  /// as it was (the crash before) and with the let-go's delta applied (the crash after). Expect both to keep the first
  /// part's position, the first by the part still owed, the second by the floor over it: never the part gone without
  /// the floor.
  #[test]
  fn a_crash_on_either_side_of_a_let_gos_publication_keeps_the_part_or_the_floor_over_it() {
    let kept = crate::daemon::audit_on_shard(|state| {
      let (register, one) = part_value(0, 2);
      let (_, two) = part_value(2, 3);
      let parts = [
        crate::state_log::record_of(&one).expect("a part"),
        crate::state_log::record_of(&two).expect("a part"),
      ];
      for part in &parts {
        state.state_logs.hold(part);
      }
      let committed = held_image_unpaged(state);
      state.state_logs.clear_changed();
      let (b, c) = (
        slates_db::register::HostId(2),
        slates_db::register::HostId(3),
      );
      state.state_logs.acknowledged(register, 2, &[b, c]);
      state.state_logs.let_go_held(register, &[b, c]);
      let (mut put, mut removed) = (Vec::new(), Vec::new());
      owed_part_changes(state, (&mut put, &mut removed));
      let after = applied(&committed, (put, removed));
      (keeps(&committed, register, 2), keeps(&after, register, 2))
    });
    assert_eq!(kept, (true, true), "(the crash before, the crash after)");
  }
}
