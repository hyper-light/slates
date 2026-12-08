//! upload-pack, the server's half of a fetch (A-640; §4.17.2 "A fetch", "The wire" and "Pieces (git)" piece 7). One
//! entry point, [`serve`], answers each exchange a client has with a repository A-614's store holds, and the [`Answer`]
//! it makes is written out a slice at a time ([`Answer::write`]), so a shard serves a clone of any size without holding
//! it and without holding its state across a wait.
//!
//! **Sources** (read 2026-11-19, git v2.50.1). The documents \[B\]: `gitprotocol-v2.adoc` ("Capability Advertisement",
//! "Command Request", "ls-refs", "fetch", "object-info"). The code \[C\]: `serve.c` (`protocol_v2_advertise_capabilities`,
//! `process_request`, `parse_command`, `receive_client_capability`), `ls-refs.c` (`ls_refs`, `send_ref`,
//! `send_possibly_unborn_head`), `upload-pack.c` (`upload_pack_advertise`, `upload_pack_v2`, `process_args`,
//! `parse_want`, `parse_want_ref`, `process_shallow`, `process_deepen_not`, `send_acks`, `process_haves_and_send_acks`,
//! `send_shallow_info`, `send_wanted_ref_info`, `create_pack_file`), `refs.c` (`expand_ref`, `ref_rev_parse_rules`) and
//! `pkt-line.c` (`packet_writer_error`).
//!
//! **One exchange a call.** [`Asked::Advertise`] is answered with the capability advertisement (§4.17.2 "The wire":
//! `agent`, `ls-refs=unborn`, `fetch=shallow wait-for-done filter ref-in-want sideband-all packfile-uris`,
//! `server-option`, `object-format`, `session-id` and `object-info=size type`). [`Asked::Request`] is answered as
//! `git upload-pack --stateless-rpc` answers one `POST`, and as an SSH session answers each request it reads whole: a
//! request is held to the advertisement first, as `serve.c` holds it, so a command or a capability not advertised
//! (`bundle-uri` until the repository offers a bundle list, `promisor-remote`) and an object format other than the
//! repository's are refused; then `ls-refs`, `fetch` or `object-info` answers it. A flush alone ends a session, and is
//! answered with nothing ([`Answer::ends_session`]). Protocol v0 and v1 (A-640 part 3) are answered as git answers them
//! over smart HTTP: the ref advertisement, and each request whole and statelessly, its acknowledgments as
//! `get_common_commits` writes them and its pack on the band the client chose (the `v0` module).
//!
//! **One position of the store.** Everything but the pack is decided and encoded while [`serve`] runs, in one turn over
//! the repository: `ls-refs` reads the refs at one position (§4.17.2 "A fetch" item 1), and `fetch` maps its arguments
//! onto A-615's negotiation over A-640 part 1's graph and encodes its sections. The pack is written as the answer is
//! stepped, by a [`PackSource`] (A-639 writes it from the store's fragments), whose bytes the answer frames on band 1, a
//! packet at a time. What a pack names, objects by position and runs of versions, never changes once written, so a push
//! that lands between two steps leaves the pack whole.
//!
//! **Refusals.** A request the server refuses is answered as git's server answers one, with `ERR <words>`, or with its
//! words on band 3 when the request asked for `sideband-all` (`packet_writer_error`); git's own words are kept where a
//! client reads them (`not our ref`, `unknown ref`, `invalid command`). A pack that cannot be finished ends with git's
//! band-3 words for it (`create_pack_file`'s "aborting due to possible repository corruption on the remote side."). The
//! answer keeps the typed [`Refusal`] for the caller to count ([`Answer::refusal`]).
//!
//! **Stricter than git, by the document's words.** A `want-ref` sent twice is refused ("It is a protocol error to send
//! want-ref for the same ref more than once" [B: gitprotocol-v2 "fetch"]); git 2.50.1 answers it. And the sections
//! after the acknowledgments come in the document's order, `shallow-info` before `wanted-refs`, which git's own client
//! requires; git 2.50.1's server wrote them the other way round (A-582 part 2).
//!
//! **Bounds.** The request's [`Admission`] bounds everything [`serve`] keeps: the decode (A-582), the negotiation
//! (A-615), the lists the arguments map to, the bytes encoded before the pack and the two packet buffers a pack is
//! framed through, each charged before it is made. A step writes at most the room its caller gives it and asks the
//! pack's source for at most one packet's data at a time, so a step's work is bounded by its room and one packet.
//!
//! **`sparse:oid`** (A-640 part 4, every protocol version): the filter's blob is resolved and read ([`sparse`]) and the
//! negotiation walks by its patterns. A blob that cannot be resolved or read is answered as git answers it when the
//! answer carries a pack: its `pack-objects` dies as it begins, so the client meets git's words on band 2 and git's
//! band-3 words, or, under protocol v0 with no band, the pack missing.
//!
//! **Owed** (GAPS): a stateful protocol v0 session, an SSH client's (git speaks v2 over SSH since 2.26);
//! `packfile-uris` answered from the store's URI packs and `bundle-uri` from its bundle list, whose choice A-624 built
//! and which the store keeps neither of yet; progress on band 2; hidden refs, which §4.17.2's "Access" makes policy.

use slates_vcs::ContentStore;

use crate::http::Version;
use crate::negotiation::{self, Filter, Run};
use crate::object_name::{CollisionAttack, ObjectFormat, ObjectId};
use crate::out::{Measure, Out};
use crate::store::{GraphFault, NamedRef, Repository, StoreGraph, StoreRefused};
use crate::v2::request::{self, Arguments, Command, CommandRequest};
use crate::v2::{self, Line, object_info};
use crate::{Admission, Hold, PastAdmission};

mod advertise;
mod answer;
mod fetch;
mod fragments;
mod refs;
mod revision;
mod sparse;
mod v0;
mod visibility;

pub use answer::{Answer, Written};
pub use fragments::{DirectWindow, Fragments, Planned, Streamed};

/// Format: the name this server gives itself in `agent`, under every protocol version, its crate's version after it;
/// receive-pack advertises the same (A-654).
pub const AGENT: &str = concat!("slates/", env!("CARGO_PKG_VERSION"));

/// Format: git's band-3 words for a pack that could not be finished (`upload-pack.c` `create_pack_file`'s
/// `abort_msg`).
pub(crate) const ABORT: &[u8] =
  b"aborting due to possible repository corruption on the remote side.";

/// A repository as upload-pack serves it. It is lent afresh for each step of an answer, so a shard's state is never held
/// across a wait.
#[derive(Clone, Copy)]
pub struct Served<'r> {
  /// The repository: its index, versions and greens (A-614).
  pub repository: &'r Repository,
  /// The content its objects are kept in.
  pub store: &'r ContentStore,
  /// The refs a client may see, each naming its green, in name order and each once: `ls-refs` answers in this order,
  /// and a `want-ref` or a `deepen-not` is looked up among them.
  pub refs: &'r [NamedRef<'r>],
  /// The branch `HEAD` names, the repository's default branch (§4.17.2 "The repository in git's terms" item 6): a ref's
  /// full name, born or not.
  pub head: &'r [u8],
}

/// What a client asks of upload-pack in one exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked<'b> {
  /// The advertisement: `GET <repo>/info/refs?service=git-upload-pack`, or an SSH session's first answer.
  Advertise,
  /// One command request, whole: a `POST <repo>/git-upload-pack`'s body, or what [`request::whole_len`] measured of an
  /// SSH session's input.
  Request(&'b [u8]),
}

/// What a fetch's pack carries, as the negotiation chose it and the client asked for it.
#[derive(Clone, Copy, Debug)]
pub struct PackPlan<'p> {
  /// Runs of a green's versions the pack carries whole, from their fragments, in the negotiation's order.
  pub runs: &'p [Run<u64>],
  /// Objects the pack carries one by one, by position, as runs (A-745: never listed an object at a time).
  pub objects: &'p crate::positions::Positions,
  /// Objects the client already holds that an unfiltered thin pack may reference as `REF_DELTA` bases.
  pub held: Option<&'p crate::positions::Positions>,
  /// The filter the runs' objects are held to, one that decides each object by its own row
  /// ([`Filter::is_per_object`]); the single objects were chosen under it already.
  pub filter: Option<&'p Filter>,
  /// `thin-pack`: a delta may name a base the client holds.
  pub thin: bool,
  /// `ofs-delta`: the client reads a delta whose base is named by its offset.
  pub ofs_delta: bool,
  /// Fresh single-tip `depth=1` shallow snapshot (`deepen 1`, not relative, empty `haves`, empty
  /// `shallow`, single distinct want): there are no historical revisions of any path in the pack,
  /// so `store::Upload` sets delta-search depth to 0 while still reusing whole stored entries and
  /// in-snapshot stored deltas directly.
  pub shallow_snapshot: bool,
  /// When the entire answer is a single verified self-contained packfile that can be streamed
  /// verbatim without re-packing (Path A: cold full clone on a clean single-pack repository),
  /// names its content id and total byte length.
  pub direct_pack: Option<(slates_vcs::ContentId, u64)>,
  /// Whether this answer took the whole-repository filtered fast path (Path B: cold filtered clone
  /// planned directly from `Repository::kinds` without commit/tree walks).
  pub whole_repo_filtered: bool,
}

/// Whole-repository cold-clone fast-path plan produced in O(R + landings) microseconds without
/// walking commits or trees once all 5 reachability/visibility/coverage guards pass.
pub(super) enum WholeRepoPlan {
  /// Path A: stream the single verified self-contained packfile verbatim from `ContentStore`.
  DirectPack(slates_vcs::ContentId, u64),
  /// Path B: stream `objects` (built directly from `Repository::kinds` + explicitly wanted objects)
  /// through pack-order emission; `filtered` distinguishes filtered clones (non-vacuity counter).
  Positions {
    objects: crate::positions::Positions,
    filtered: bool,
  },
}

/// Evaluates the exact 5-condition whole-repository clone guard in O(R + landings) with zero
/// object reads:
/// 1. `haves.is_empty() && shallow.is_empty() && deepen.is_none() && !wants.is_empty()`
/// 2. `filter` is `None` or per-object and size-free (`BlobNone`, `ObjectType`, size-free `Combine`)
/// 3. `repository.whole_repo_reachable() && repository.next_position() > 0`
/// 4. Zero live refs hidden by read policy (`repository.all_live_refs_visible(served.refs)`)
/// 5. Full live-tip coverage (every live head position in `repository` is in `request.wants`)
pub(super) fn whole_repo_plan(
  graph: &StoreGraph<'_>,
  served: &Served<'_>,
  request: &negotiation::Request<'_>,
  ofs_delta: bool,
) -> Option<WholeRepoPlan> {
  let repo = served.repository;
  let eligible = request.haves.is_empty()
    && request.shallow.is_empty()
    && request.deepen.is_none()
    && !request.wants.is_empty()
    && request
      .filter
      .is_none_or(|filter| filter.is_per_object() && !filter.reads_size())
    && repo.whole_repo_reachable()
    && repo.next_position() > 0
    && repo.all_live_refs_visible(served.refs);
  if !eligible {
    return None;
  }
  // Short-circuit non-whole-repo requests (such as multi-thousand-blob promisor fetches) in O(W)
  // OID comparisons before performing W LSM index lookups in `sorted_want_positions`.
  let first_head = repo.live_head_positions().next()?;
  let first_head_id = repo.id_at(served.store, first_head)?;
  if !request.wants.contains(&first_head_id) {
    return None;
  }
  let want_positions = sorted_want_positions(graph, request.wants)?;
  let covers_all_tips = repo
    .live_head_positions()
    .all(|pos| want_positions.binary_search(&pos).is_ok());
  if !covers_all_tips {
    return None;
  }
  if request.filter.is_none()
    && ofs_delta
    && !repo.has_unpacked_objects()
    && let Some((pack_id, meta)) = repo.single_pack()
    && meta.entry_count == repo.next_position()
    && !meta.has_external_ref_deltas
  {
    return Some(WholeRepoPlan::DirectPack(pack_id, meta.len));
  }
  let (objects, filtered) = match request.filter {
    None => (
      crate::positions::Positions::span(0, repo.next_position()),
      false,
    ),
    Some(filter) => (
      whole_repo_filtered_positions(graph, repo, filter, &want_positions),
      true,
    ),
  };
  Some(WholeRepoPlan::Positions { objects, filtered })
}

/// Resolves every wanted id to its repository position, returning sorted deduplicated positions
/// or `None` if any want is missing.
fn sorted_want_positions(graph: &StoreGraph<'_>, wants: &[ObjectId]) -> Option<Vec<u64>> {
  use crate::negotiation::Graph as _;
  let mut positions = Vec::with_capacity(wants.len());
  for id in wants {
    positions.push(graph.node(id)?);
  }
  positions.sort_unstable();
  positions.dedup();
  Some(positions)
}

/// Builds the exact whole-repository filtered object set in O(landings) from `Repository::kinds`
/// plus explicitly wanted objects and peeled tag targets (matching `negotiation::objects`).
fn whole_repo_filtered_positions(
  graph: &StoreGraph<'_>,
  repo: &Repository,
  filter: &Filter,
  want_positions: &[u64],
) -> crate::positions::Positions {
  use crate::negotiation::Graph as _;
  let mut runs: Vec<(u64, u64)> = Vec::new();
  for (&start, &(end, kind)) in repo.kinds() {
    if !filter.admits(kind, 0, 0) || start >= end {
      continue;
    }
    if let Some(last) = runs.last_mut()
      && last.1 == start
    {
      last.1 = end;
    } else {
      runs.push((start, end));
    }
  }
  let mut objects = crate::positions::Positions::of_ascending_runs(runs);
  for &want in want_positions {
    let mut current = want;
    loop {
      match repo.kind_at(current) {
        Some(crate::object_name::Kind::Tag) => {
          objects.insert(current);
          let Some(next) = graph.target(current) else {
            break;
          };
          current = next;
        }
        Some(
          crate::object_name::Kind::Commit
          | crate::object_name::Kind::Tree
          | crate::object_name::Kind::Blob,
        ) => {
          objects.insert(current);
          break;
        }
        None => break,
      }
    }
  }
  objects
}

/// Returns `true` when `request` asks for a fresh single-tip `depth=1` shallow snapshot
/// (`deepen 1`, not relative, empty `haves`, empty `shallow`, and a single distinct wanted commit).
/// Such a pack holds at most one revision of every path, so cross-file delta search buys negligible
/// size savings while dominating cold shallow-clone CPU.
pub(super) fn is_shallow_snapshot(request: &crate::negotiation::Request<'_>) -> bool {
  matches!(
    request.deepen,
    Some(crate::negotiation::Deepen::Depth {
      depth: 1,
      relative: false,
    })
  ) && request.haves.is_empty()
    && request.shallow.is_empty()
    && request
      .wants
      .first()
      .is_some_and(|first| request.wants.iter().all(|id| id == first))
}

/// Why a pack's source could not go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackRefused {
  /// The store could not read an object the pack carries.
  Store(StoreRefused),
  /// What the pack would keep is past the request's admission.
  PastAdmission(PastAdmission),
  /// The pack's trailer met a SHA-1 collision attack.
  Collision(CollisionAttack),
}

/// Where a fetch's pack comes from: A-639 writes it from the store's fragments and kept compressed objects
/// ([`Fragments`]). A source may write many packs at once; each keeps its own state in [`PackSource::Pack`].
pub trait PackSource {
  /// One pack being written: what the source keeps between steps. It borrows nothing of the store, which is lent again
  /// for each step.
  type Pack;

  /// Begins the pack `plan` names, keeping within `admission` what it must hold until the pack's end.
  fn begin(
    &mut self,
    served: &Served<'_>,
    plan: &PackPlan<'_>,
    admission: &mut Admission,
  ) -> Result<Self::Pack, PackRefused>;

  /// Writes `pack`'s next bytes to `out`, at most `room` of them, doing at most a turn's work toward them: whether any
  /// are left after them. A call may work and write nothing yet; the answer then asks again at its next step, so each
  /// call must bring the pack nearer its end. What a turn's work holds only for a while (A-653 continued (4): a delta
  /// search over an object past a window) is charged to the request's `admission` as it begins and given back as it
  /// ends, within the same request.
  fn write(
    &mut self,
    served: &Served<'_>,
    pack: &mut Self::Pack,
    admission: &mut Admission,
    out: &mut Vec<u8>,
    room: usize,
  ) -> Result<bool, PackRefused>;

  /// The check a step's work asks between its units (A-745, §4.17.1 "A fetch's answer" rule 3: every slice a turn at a
  /// time under the shard's step quantum): whether the owner's quantum, begun as this is called, is spent. Never, by
  /// default: a source with no clock of its owner's has a step do all its work, as [`Answer::write`] does.
  fn turn(&self) -> impl FnMut() -> bool + 'static {
    || false
  }

  /// What a step of choosing the pack's objects did resolving their ids (A-911,
  /// [`crate::store::PositionCounts`]), for the owner to count. Nothing by default.
  fn chose(&mut self, _counts: crate::store::PositionCounts) {}
}

/// Why upload-pack refused an exchange. Each is answered to the client in words, git's where it has them
/// ([`Refusal::words`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
  /// The request is not one protocol v2 reads (A-582's refusal), or an answer could not be written.
  Wire(v2::Refusal),
  /// A protocol v0 or v1 request the pack protocol does not read: bytes that are no pkt-lines, a line out of its
  /// place, a request that ends before its wants' flush, or bytes after its end.
  Request {
    /// Where the packet at fault begins, or where the bytes ended.
    at: u64,
  },
  /// A protocol v0 or v1 line that is no client line (A-604's refusal).
  Line {
    /// Where its packet begins.
    at: u64,
    /// Why.
    refusal: crate::v0::LineRefusal,
  },
  /// A protocol v0 or v1 answer's line the protocol cannot carry (A-604's refusal).
  Write(crate::v0::WriteRefusal),
  /// A command the server does not advertise (`parse_command`: "invalid command").
  Command(Command),
  /// A capability the server does not advertise (`receive_client_capability`: "unknown capability").
  Capability,
  /// The request's object format is not the repository's, or one git does not know (`process_request`: "mismatched
  /// object format").
  ObjectFormat {
    /// The repository's.
    server: ObjectFormat,
    /// The request's, `None` for a name git does not know.
    client: Option<ObjectFormat>,
  },
  /// A `want-ref` naming no ref the client may see, or one with no commit (`parse_want_ref`: "unknown ref").
  UnknownRef {
    /// The name, as the client sent it.
    name: Vec<u8>,
  },
  /// A `want-ref` sent twice.
  WantRefTwice {
    /// The name.
    name: Vec<u8>,
  },
  /// A `deepen-not` that names no ref by any of git's patterns (`process_deepen_not`: "deepen-not is not a ref").
  DeepenNotRef {
    /// What the client sent.
    rev: Vec<u8>,
  },
  /// A `deepen-not` that names two refs or more (`process_deepen_not`: "ambiguous deepen-not").
  DeepenNotAmbiguous {
    /// What the client sent.
    rev: Vec<u8>,
  },
  /// A `filter` spec that is not one git reads.
  Filter(negotiation::filter::Refusal),
  /// A `sparse:oid` filter's `<blob-ish>` that names nothing: a ref or a path the repository does not hold, an object
  /// it holds no tree of, or an index path, which a served repository holds none of (A-640 part 4; git's
  /// `filter_sparse_oid__init`: "unable to access sparse blob in '%s'").
  SparseBlob {
    /// The `<blob-ish>`, as the client sent it.
    name: Vec<u8>,
  },
  /// A `sparse:oid` filter's `<blob-ish>` in a form of git's revision syntax this server does not resolve yet: a parent
  /// or an ancestor (`~`, `^`), a peel or a reflog (`^{...}`, `@{...}`), or a search of commit messages (`:/`).
  /// Answered with git's words for a name that names nothing, and why.
  SparseForm {
    /// The `<blob-ish>`, as the client sent it.
    name: Vec<u8>,
  },
  /// A `sparse:oid` filter's `<blob-ish>` whose path is relative (`./`, `../`), which needs a work tree a served
  /// repository has none of (`resolve_relative_path`: "relative path syntax can't be used outside working tree").
  SparseRelative,
  /// A `sparse:oid` filter's `<blob-ish>` naming an object that is no blob the store holds ("unable to parse sparse
  /// filter data in %s").
  SparseData {
    /// What it names.
    id: ObjectId,
  },
  /// A `sparse:oid` filter's blob past git's limit, its final newline counted (`add_patterns_from_blob_to_list`: git
  /// warns "ignoring excessively large pattern blob: %s", then refuses as for [`Refusal::SparseData`]).
  SparseTooLarge {
    /// The blob.
    id: ObjectId,
  },
  /// The negotiation refused (A-615).
  Negotiation(negotiation::Refusal),
  /// A read the store could not make while the answer was made (A-640 part 1).
  Store(GraphFault),
  /// A read paused on a let-go pack window (`Waited`) that the caller could not bring back (A-864,
  /// A-958).
  WindowAway(Option<crate::store::packed::Waited>),
  /// The pack's source refused.
  Pack(PackRefused),
  /// What the answer would keep is past the request's admission.
  PastAdmission(PastAdmission),
  /// The served refs are not in name order, each once, as [`Served::refs`] must be: where the first out of place is.
  Refs {
    /// Its index.
    at: usize,
  },
}

impl Refusal {
  /// What the client is told, in git's words where it has them.
  pub fn words(&self) -> Vec<u8> {
    match self {
      Refusal::Wire(_) => said(&[b"upload-pack: the request is not one protocol v2 reads"]),
      Refusal::Request { .. } | Refusal::Line { .. } => {
        said(&[b"upload-pack: the request is not one the pack protocol reads"])
      }
      Refusal::Write(_) => said(&[b"upload-pack: an answer's line could not be written"]),
      Refusal::Command(command) => said(&[b"invalid command '", command.name(), b"'"]),
      Refusal::Capability => said(&[b"upload-pack: unknown capability"]),
      Refusal::ObjectFormat { server, client } => said(&[
        b"mismatched object format: server ",
        server.name().as_bytes(),
        b"; client ",
        client.map_or(b"unknown".as_slice(), |format| format.name().as_bytes()),
      ]),
      Refusal::UnknownRef { name } => said(&[b"unknown ref ", name]),
      Refusal::WantRefTwice { name } => said(&[b"upload-pack: want-ref sent twice: ", name]),
      Refusal::DeepenNotRef { rev } => said(&[
        b"git upload-pack: deepen-not is not a ref: deepen-not ",
        rev,
      ]),
      Refusal::DeepenNotAmbiguous { rev } => {
        said(&[b"git upload-pack: ambiguous deepen-not: deepen-not ", rev])
      }
      Refusal::Filter(_) => said(&[b"upload-pack: invalid filter-spec"]),
      Refusal::SparseBlob { name } => said(&[SPARSE_BLOB, name, b"'"]),
      Refusal::SparseForm { name } => said(&[SPARSE_BLOB, name, b"': ", SPARSE_FORMS]),
      Refusal::SparseRelative => {
        said(&[b"relative path syntax can't be used outside working tree"])
      }
      Refusal::SparseData { id } | Refusal::SparseTooLarge { id } => {
        said(&[b"unable to parse sparse filter data in ", &hex(id)])
      }
      Refusal::Negotiation(refusal) => negotiation_words(refusal),
      Refusal::Store(_) | Refusal::WindowAway(_) | Refusal::Pack(_) => said(&[ABORT]),
      Refusal::PastAdmission(_) => said(&[PAST_ADMISSION]),
      Refusal::Refs { .. } => said(&[b"upload-pack: the server's refs are out of order"]),
    }
  }

  /// What git's `pack-objects` warns of before it dies of this refusal, in git's words: a `sparse:oid` filter's blob
  /// past git's limit (`add_patterns_from_blob_to_list`); `None` for every other refusal.
  pub(super) fn warning(&self) -> Option<Vec<u8>> {
    if let Refusal::SparseTooLarge { id } = self {
      Some(said(&[
        b"ignoring excessively large pattern blob: ",
        &hex(id),
      ]))
    } else {
      None
    }
  }
}

/// Format: git's words for a `sparse:oid` filter's `<blob-ish>` that names nothing, before the name and its closing
/// quote (`list-objects-filter.c` `filter_sparse_oid__init`).
const SPARSE_BLOB: &[u8] = b"unable to access sparse blob in '";

/// Format: why a `<blob-ish>` of a form this server does not resolve is answered as naming nothing: what it resolves.
const SPARSE_FORMS: &[u8] =
  b"this server resolves an object's full or abbreviated name, git describe's name or a \
  ref, alone or with :<path>";

/// Format: the words for a request past its admission.
const PAST_ADMISSION: &[u8] = b"upload-pack: the request needs more room than the server admits";

/// The words for a negotiation's refusal, git's where it has them (`parse_want`, `process_shallow`,
/// `deepen_by_rev_list`, `process_deepen`).
fn negotiation_words(refusal: &negotiation::Refusal) -> Vec<u8> {
  match refusal {
    negotiation::Refusal::NotOurs { id } => said(&[b"upload-pack: not our ref ", &hex(id)]),
    negotiation::Refusal::ShallowNotCommit { id } => said(&[b"invalid shallow object ", &hex(id)]),
    negotiation::Refusal::DeepenNotHeld { id } => said(&[
      b"upload-pack: deepen-not names an object not held: ",
      &hex(id),
    ]),
    negotiation::Refusal::NothingSelected => said(&[b"no commits selected for shallow requests"]),
    negotiation::Refusal::ZeroDepth => said(&[b"Invalid deepen: 0"]),
    negotiation::Refusal::Filter(_) => said(&[b"upload-pack: filter not served"]),
    negotiation::Refusal::PastAdmission(_) => said(&[PAST_ADMISSION]),
  }
}

/// The words `parts` make, in order.
fn said(parts: &[&[u8]]) -> Vec<u8> {
  parts.concat()
}

/// `id` in lower-case hexadecimal.
fn hex(id: &ObjectId) -> Vec<u8> {
  let mut bytes = Vec::with_capacity(id.format().hex_len());
  id.write_hex(&mut bytes);
  bytes
}

/// A refusal, and whether its answer is multiplexed (`sideband-all`), which puts its words on band 3.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Refused {
  /// Why.
  refusal: Refusal,
  /// Whether the request asked for `sideband-all`.
  multiplexed: bool,
}

impl Refused {
  /// `refusal`, answered outside a multiplexed response.
  fn plain(refusal: Refusal) -> Refused {
    Refused {
      refusal,
      multiplexed: false,
    }
  }
}

/// Answers one exchange, A-640's entry point: what `asked` asks of the repository `served` holds, at protocol `version`,
/// with the pack it carries (if any) from `packs`, everything it keeps until its end within `admission`. A refused
/// exchange is answered too, as git's server answers one, and [`Answer::refusal`] says why.
pub fn serve<P: PackSource>(
  served: &Served<'_>,
  version: Version,
  asked: Asked<'_>,
  packs: &mut P,
  admission: &mut Admission,
) -> Answer<P::Pack> {
  serve_with(served, version, asked, packs, admission, false)
}

/// [`serve`], a protocol v2 `fetch`'s choice of the objects its pack sends one by one left to the answer's steps
/// (A-745, §4.17.1 "A fetch's answer" rule 3): the answer is made with what the request bounds decided and the sections
/// before the pack encoded, and [`Answer::write_within`] then chooses the objects a unit at a time within its owner's
/// quantum, lent the repository for each step, before the pack begins. Everything else is answered as [`serve`]
/// answers it.
pub fn serve_in_turns<P: PackSource>(
  served: &Served<'_>,
  version: Version,
  asked: Asked<'_>,
  packs: &mut P,
  admission: &mut Admission,
) -> Answer<P::Pack> {
  serve_with(served, version, asked, packs, admission, true)
}

/// [`serve`] or [`serve_in_turns`], as `turns` says.
fn serve_with<P: PackSource>(
  served: &Served<'_>,
  version: Version,
  asked: Asked<'_>,
  packs: &mut P,
  admission: &mut Admission,
  turns: bool,
) -> Answer<P::Pack> {
  let made = match (version, asked) {
    (Version::V2, Asked::Advertise) => advertise::answer(served.repository.format(), admission)
      .map(Answer::whole)
      .map_err(Refused::plain),
    (Version::V2, Asked::Request(bytes)) => request(served, bytes, packs, admission, turns),
    (Version::V0 | Version::V1, Asked::Advertise) => v0::advertisement(served, version, admission)
      .map(Answer::whole)
      .map_err(Refused::plain),
    (Version::V0 | Version::V1, Asked::Request(bytes)) if turns => {
      v0::answer_in_turns(served, bytes, packs, admission).map_err(Refused::plain)
    }
    (Version::V0 | Version::V1, Asked::Request(bytes)) => {
      v0::answer(served, bytes, packs, admission).map_err(Refused::plain)
    }
  };
  made.unwrap_or_else(Answer::refused)
}

/// Answers the v2 command request `bytes` hold whole.
fn request<P: PackSource>(
  served: &Served<'_>,
  bytes: &[u8],
  packs: &mut P,
  admission: &mut Admission,
  turns: bool,
) -> Result<Answer<P::Pack>, Refused> {
  refs::check_order(served.refs).map_err(Refused::plain)?;
  let before = admission.left();
  let command = match request::decode(bytes, admission) {
    Ok(request::Request::End) => return Ok(Answer::end()),
    Ok(request::Request::Command(command)) => command,
    Err(refusal) => return Err(Refused::plain(Refusal::Wire(refusal))),
  };
  // A-745: the decoded command lives until its answer is made, then is dropped, so its charge is given back then and
  // never pins the room the answer is written within.
  let decoded = admission.held_since(before);
  advertise::check(&command, served.repository.format()).map_err(Refused::plain)?;
  let graph = StoreGraph::new(served.repository, served.store, served.refs);
  let answered = command_answer(served, &graph, (command, decoded), packs, admission, turns);
  // What its walk did resolving ids, told as a step in turns tells it (A-911), with its longest unit's entries.
  let mut counts = graph.take_position_counts();
  counts.entries_most = answered.as_ref().map_or(0, Answer::entries_most);
  packs.chose(counts);
  answered
}

/// Answers `command`, held to the advertisement already.
fn command_answer<P: PackSource>(
  served: &Served<'_>,
  graph: &StoreGraph<'_>,
  (command, decoded): (CommandRequest<'_>, Hold),
  packs: &mut P,
  admission: &mut Admission,
  turns: bool,
) -> Result<Answer<P::Pack>, Refused> {
  let answered = match command.arguments {
    // A fetch gives its decoded lines back as soon as it has read them (A-745), before its negotiation's tables.
    Arguments::Fetch(arguments) => {
      return fetch::answer(graph, served, (arguments, decoded), packs, admission, turns);
    }
    Arguments::LsRefs(arguments) => refs::ls_refs(graph, served, &arguments, admission)
      .map(Answer::whole)
      .map_err(Refused::plain),
    Arguments::ObjectInfo(arguments) => {
      return object_info_answer(graph, served, (arguments, decoded), admission, turns);
    }
    Arguments::BundleUri => Err(Refused::plain(Refusal::Command(Command::BundleUri))),
  };
  admission.release(decoded);
  answered
}

/// Owned protocol v2 `object-info` arguments preserved across cooperative [`visibility::WantVisibility`]
/// turns alongside their decode [`Hold`].
struct PendingObjectInfo {
  arguments: Vec<Line<object_info::Argument>>,
  decoded: Hold,
}

impl PendingObjectInfo {
  /// Releases the decoded arguments hold when verification aborts early.
  fn release(self, admission: &mut Admission) {
    drop(self.arguments);
    admission.release(self.decoded);
  }

  /// Emits the `object-info` response once [`visibility::WantVisibility`] has classified every
  /// non-tip requested oid, releasing `decoded` once emission finishes.
  fn finish<K>(
    self,
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    checked: &visibility::WantVisibility,
    admission: &mut Admission,
  ) -> Result<Answer<K>, Refused> {
    let emitted = object_info_emit(
      graph,
      served,
      &self.arguments,
      ObjectVisibility::Checked(checked),
      admission,
    );
    drop(self.arguments);
    admission.release(self.decoded);
    emitted.map(Answer::whole).map_err(Refused::plain)
  }
}

/// Pre-verified visibility verdict consulted by [`VisibleObjects`] during `object-info` emission
/// (zero graph walks per oid).
enum ObjectVisibility<'v> {
  /// Zero visible refs: every object answers as unknown.
  NoneVisible,
  /// Every existing requested object is proven visible (`all_objects_visible` or all tips).
  AllVisible,
  /// Filtered repository verified by [`visibility::WantVisibility`]: every existing object whose
  /// position is absent from `unresolved` is visible.
  Checked(&'v visibility::WantVisibility),
}

/// Object metadata visible through `graph`: objects not reachable from any visible ref answer as
/// absent so hidden refs cannot be probed via `object-info` (`size` or `type`).
struct VisibleObjects<'g, 'r, 'v> {
  /// The repository graph restricted to visible refs.
  graph: &'g StoreGraph<'r>,
  /// The underlying store metadata.
  stored: object_info::Stored<'r>,
  /// Pre-verified visibility rule for every requested oid.
  visibility: ObjectVisibility<'v>,
}

impl object_info::ObjectInfo for VisibleObjects<'_, '_, '_> {
  fn info(&self, id: &ObjectId) -> Option<object_info::ObjectMeta> {
    if self.graph.fault().is_some() {
      return None;
    }
    match self.visibility {
      ObjectVisibility::NoneVisible => None,
      ObjectVisibility::AllVisible => self.stored.info(id),
      ObjectVisibility::Checked(checked) => {
        let row = self.stored.repository.object(self.stored.content, id)?;
        if checked.is_unresolved(row.position) {
          return None;
        }
        Some(object_info::ObjectMeta {
          size: row.len,
          kind: row.kind,
        })
      }
    }
  }
}

/// Yields every requested [`ObjectId`] from `object-info` `arguments` in request order.
fn object_info_oids(
  arguments: &[Line<object_info::Argument>],
) -> impl Iterator<Item = ObjectId> + '_ {
  arguments.iter().filter_map(|line| match line.value {
    object_info::Argument::Oid(id) => Some(id),
    object_info::Argument::Size | object_info::Argument::Type => None,
  })
}

/// The `object-info` answer to `arguments`, each size and type from the store's rows (A-624's
/// `Stored`), restricted to objects reachable from visible refs through the shared
/// [`visibility::WantVisibility`] engine (A-958). In `turns` mode, non-tip visibility on filtered
/// repositories steps cooperatively through [`Answer::verifying`] so large `object-info` batches
/// never overrun a shard quantum.
fn object_info_answer<K>(
  graph: &StoreGraph<'_>,
  served: &Served<'_>,
  (arguments, decoded): (Vec<Line<object_info::Argument>>, Hold),
  admission: &mut Admission,
  turns: bool,
) -> Result<Answer<K>, Refused> {
  // A note an earlier read left is not this request's (matching `upload/answer.rs` and
  // `store/upload.rs`): clear stale waiting state before proving visibility.
  let _ = served.repository.waiting();
  let immediate =
    if object_info_oids(&arguments).next().is_none() || visibility::all_objects_visible(served) {
      Some(ObjectVisibility::AllVisible)
    } else if served.refs.is_empty() {
      Some(ObjectVisibility::NoneVisible)
    } else {
      None
    };
  if let Some(vis) = immediate {
    let emitted = object_info_emit(graph, served, &arguments, vis, admission);
    drop(arguments);
    admission.release(decoded);
    return emitted.map(Answer::whole).map_err(Refused::plain);
  }
  match visibility::WantVisibility::begin_classify(
    graph,
    served,
    object_info_oids(&arguments),
    admission,
  ) {
    Ok(visibility::BegunVisibility::Done) => {
      let emitted = object_info_emit(
        graph,
        served,
        &arguments,
        ObjectVisibility::AllVisible,
        admission,
      );
      drop(arguments);
      admission.release(decoded);
      emitted.map(Answer::whole).map_err(Refused::plain)
    }
    Ok(visibility::BegunVisibility::Checking(vis)) if turns => {
      Ok(Answer::verifying(answer::Verifying::new(
        *vis,
        answer::PendingVerification::ObjectInfo(PendingObjectInfo { arguments, decoded }),
      )))
    }
    Ok(visibility::BegunVisibility::Checking(vis)) => {
      let mut vis = *vis;
      let outcome = vis.finish_all(graph, served, admission);
      vis.release_traversal(admission);
      let emitted = outcome.and_then(|()| {
        object_info_emit(
          graph,
          served,
          &arguments,
          ObjectVisibility::Checked(&vis),
          admission,
        )
      });
      vis.release(admission);
      drop(arguments);
      admission.release(decoded);
      emitted.map(Answer::whole).map_err(Refused::plain)
    }
    Err(refusal) => {
      drop(arguments);
      admission.release(decoded);
      Err(Refused::plain(refusal))
    }
  }
}

/// Measures, charges to `admission`, and emits an `object-info` response using `visibility` in two
/// total passes (one measure pass + one write pass via [`object_info_charged`]), aborting with
/// [`Refusal::Store`] on any store fault recorded on `graph`.
fn object_info_emit(
  graph: &StoreGraph<'_>,
  served: &Served<'_>,
  arguments: &[Line<object_info::Argument>],
  visibility: ObjectVisibility<'_>,
  admission: &mut Admission,
) -> Result<Vec<u8>, Refusal> {
  let objects = VisibleObjects {
    graph,
    stored: object_info::Stored {
      repository: served.repository,
      content: served.store,
    },
    visibility,
  };
  object_info_charged(
    graph,
    arguments,
    served.repository.format(),
    &objects,
    admission,
  )
}

/// Measures, charges to `admission`, and emits an `object-info` response using `objects` in two
/// total passes (one measure pass + one write pass via [`object_info::write_answer_to`]), aborting
/// with [`Refusal::Store`] on any store fault recorded on `graph`.
fn object_info_charged(
  graph: &StoreGraph<'_>,
  arguments: &[Line<object_info::Argument>],
  format: crate::object_name::ObjectFormat,
  objects: &impl object_info::ObjectInfo,
  admission: &mut Admission,
) -> Result<Vec<u8>, Refusal> {
  let (bytes, ()) = charged(admission, |out| {
    object_info::write_answer_to(arguments, format, objects, out).map_err(Refusal::Wire)?;
    match graph.fault() {
      Some(fault) => Err(Refusal::Store(fault)),
      None => Ok(()),
    }
  })?;
  Ok(bytes)
}

/// Where an answer's bytes go while it is made: a count first, then the bytes, so they are charged before they are made.
enum Sink<'v> {
  /// Counting.
  Measure(Measure),
  /// Writing.
  Bytes(&'v mut Vec<u8>),
}

impl Out for Sink<'_> {
  fn put(&mut self, bytes: &[u8]) {
    match self {
      Sink::Measure(measure) => measure.put(bytes),
      Sink::Bytes(written) => written.put(bytes),
    }
  }
}

/// The bytes `write` writes, charged to `admission` before they are made: written once to count them, then again into
/// a buffer of that size. Answers them, and what `write` answered the second time.
fn charged<T>(
  admission: &mut Admission,
  mut write: impl FnMut(&mut Sink<'_>) -> Result<T, Refusal>,
) -> Result<(Vec<u8>, T), Refusal> {
  let mut counting = Sink::Measure(Measure::default());
  write(&mut counting)?;
  let len = match counting {
    Sink::Measure(Measure(len)) => len,
    Sink::Bytes(_) => 0,
  };
  admission.charge(len).map_err(Refusal::PastAdmission)?;
  let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
  let answered = write(&mut Sink::Bytes(&mut bytes))?;
  Ok((bytes, answered))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "../tests/object_info_visibility.rs"]
mod object_info_visibility_tests;
