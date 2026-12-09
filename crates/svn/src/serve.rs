//! One ra_svn connection, the server's side, with no I/O (§4.17.4 "5. The wire", piece 7; A-656):
//! the greeting and authentication (A-599's [`handshake::Server`]), then every command the client
//! sends, each answered as `svnserve`'s command loop answers it (`serve.c` `serve` and
//! `svn_ra_svn__handle_commands2` over `main_commands`; Subversion's `1.14.x` at `d434dc14`, 1.15.0
//! alike):
//! - the read commands (A-613's [`reads::answer`]), a long answer's rest resumed a slice at a time
//!   within the caller's room ([`reads::Stream`]);
//! - `get-lock` and `get-locks` from [`Sources::locks`] at [`Sources::now`] (A-693 part 1,
//!   [`reads::answer_lock_read`]);
//! - `reparent`: a trivial auth request, then the session moved to the URL's path, or "'…' is not
//!   the same repository as '…'" (170000) for a URL outside the repository;
//! - `update`, `switch`, `status` and `diff`: the reporter's exchange (A-616's [`Exchange`]), its
//!   drive written within the caller's room and steps;
//! - `commit`: A-655's entry point and drive (**A commit**, below);
//! - `lock`, `lock-many`, `unlock` and `unlock-many` (A-693 part 2, [`locks`]): judged against the
//!   lock table, their entries landed by the caller through the owner's step, then answered;
//! - `change-rev-prop` and `change-rev-prop2` (A-702, [`revprops`]): answered as `svnserve`
//!   answers a repository with no pre-revprop-change hook, after its checks;
//! - `replay` and `replay-range` (A-703, [`replays`]): the revisions' replays over the editor;
//! - every other command of `svnserve`'s set, until its piece lands (none is left): answered as a
//!   command `svnserve`
//!   does not know, "Unknown editor command '…'" (210001), which a stock client reads as a server
//!   without it, and counted
//!   ([`Turn::Unserved`]); the connection goes on;
//! - an item that is no command ends the connection, as `svnserve` ends it.
//!
//! **Authentication for one command.** Where a command needs access the session's principal lacks,
//! the session is anonymous and the client could authenticate, `svnserve` asks for authentication
//! in the middle of the command, decides again with the principal the client proves, and keeps that
//! principal for the rest of the connection (`must_have_access`, `serve.c` 807-850). So does the
//! connection, for `commit`, which needs write access (A-655's [`Begun::Authenticate`]), for
//! `update`, which needs to read its target, and for the reads that check their path first
//! (`get-file`, `get-dir`, `check-path`, `stat`, `get-iprops`, `list`: A-613's
//! [`reads::Outcome::Authenticate`]): the request lists `EXTERNAL` and `CRAM-MD5` alone
//! ([`handshake::Server::for_command`]), the caller answers what it asks as in the handshake, and
//! once the client is established ([`Turn::Established`]) the command runs again at the next call,
//! judged by the new principal's rules with no trivial auth request before its answer, or is
//! refused "Authorization failed" (170001) where the new principal lacks the access too. A session
//! has one read rule: the rules the repository's authorization file gives its principal (A-606,
//! A-613's eighth slice), compiled at the first command that reads and again once an authentication
//! has changed the principal (`Established::compiled_read_rules`), and asked through
//! [`authz::may_read`] by the read commands, an update's target and the update's drive alike
//! (A-656 continued (2)), so a read run again after its authentication is judged by the principal
//! the client proved.
//!
//! **A commit.** The client's `commit` is handed to the caller ([`Turn::CommitAsked`]), which gives
//! the transaction's name, its instant and its room ([`Connection::commit`]). A-655's entry point
//! decides the principal's access and answers ([`commit_drive::commit`]); the client's editor
//! commands then go to its drive ([`Drive::command`]), which writes each early refusal at once, the
//! client pipelining (`edit-pipeline`). Where `svnserve` runs a hook inside a command, start-commit
//! at `open-root` and pre-commit at `close-edit` (A-661), the drive waits ([`Turn::Hook`]): the
//! caller runs it over the transaction ([`Connection::pending`]) and answers
//! ([`Connection::answer_hook`]); a failure is the command's, and the client's commands are then
//! dropped until its `abort-edit` or `success` (`editorp.c` 1149-1208). Once pre-commit passed,
//! `close-edit`'s verdict accepts the work ([`Turn::Accepted`]): the caller makes it through the
//! owner's commit step (A-655's revision of the work and the repository's commit) and answers with
//! the revision made ([`Connection::committed`]: `close-edit`'s success, the trivial auth request
//! and the new revision, `serve.c` 1555-1577 and `editorp.c` 888-905), or refuses it in the step's
//! words ([`Connection::not_committed`], [`Uncommitted::Step`]): the refusal is `close-edit`'s
//! failure, and the client's commands are then read and dropped until its `abort-edit` or
//! `success`, as `svn_ra_svn_drive_editor2` drops them (`editorp.c` 1149-1208). Until the owner's
//! step appends through the repository's logs (A-655 part 2b), the daemon refuses every work
//! ([`Uncommitted::NotServed`]); nothing else applies one.
//!
//! **One connection, two transports.** The same connection serves `svn://` over TCP and
//! `svnserve -t` through an SSH tunnel (piece 12): a tunnel's user comes in through the repository
//! its caller names for the client's URL ([`handshake::Repository::tunnel_user`]), and `EXTERNAL`
//! takes it, as `svnserve -t` takes its tunnel's.
//!
//! **What the caller does.** It hands over the client's bytes not yet taken, writes what is
//! appended, and answers what a [`Turn`] asks: resolves the client's URL ([`Connection::open`] or
//! [`Connection::refuse`]), gives a CRAM-MD5 challenge's parts ([`Connection::challenge`]) and a
//! user's key ([`Connection::key`]), begins a commit and makes or refuses its work, and from the
//! session's establishment on hands over the repository's [`Sources`] with every call, with the
//! instant its locks are judged at. What the connection waits on its client for, which the caller's
//! waits are learned by, is [`Connection::waiting`].
//!
//! **Bounds.** Every bound is the caller's: one item's bytes, the report's room and the nodes a
//! drive holds open at once ([`Limits`], each derived from its shard's budget), and a commit's room
//! ([`CommitStart`], from its admission); the deepest list a command holds is `svnserve`'s own
//! deepest prototype ([`COMMAND_DEPTH`]), so a list nested deeper than any command takes ends the
//! connection where `svnserve` would read on to 64 levels.
//!
//! No I/O, no clock, no randomness, no panic.

mod locks;
pub use locks::{LockHookCall, PreHooked};
pub use revprops::{
  RevisionPropertyAction, RevisionPropertyCall, RevisionPropertyChange, changed_properties,
  pre_revprop_change, revision_property_refused,
};
mod replays;
mod revprops;
#[cfg(test)]
mod tests;

use std::ffi::CStr;

use crate::authz::{self, Authz};
use crate::commit::drive::{self as commit_drive, Begun, Drive, Due, Pending, Start, Step, Work};
use crate::commit::revision::StepRefusal;
use crate::handshake::{
  self, Access, ClientOpen, CommandMechanisms, CramAccount, CramKey, CramVerdict, Principal,
  Repository, Session, Unserved, Verdict,
};
use crate::index::{Index, Revision};
use crate::lock::{AprTime, LockTable};
use crate::ra_svn::{self, Bounds, ItemError, Parsed, Parser, Value};
use crate::reads::{self, Outcome, Stream};
use crate::report::exchange::{Awaiting, Budget, Exchange, Opened, Turn as ExchangeTurn};
use crate::report::{
  self, Context, ReportFailure, Request, RequestKind, join_fspath, repository_path, uri_decode,
  write_empty_success, write_trivial_auth,
};

/// The deepest list a command holds: `lock-many`'s and `unlock-many`'s, each target a list holding
/// its revision's or token's list, inside the targets' list, inside the parameters, inside the
/// command.
/// Format: `serve.c` `lock_many`'s `"(?c)bl"` with each target `"c(?r)"`, five lists deep.
pub const COMMAND_DEPTH: usize = 5;

/// The longest word a stock parser takes.
/// Format: `marshal.c` `MAX_WORD_LENGTH`, 1.14 and 1.15 alike.
const LONGEST_WORD: usize = 24;

/// What one parsed item costs, by which an item's bytes bound its count.
/// Derived: the size of the item codec's own value, `size_of::<Value>()`.
const PARSED_ITEM_BYTES: usize = size_of::<Value<'static>>();

/// Builds the canonical `ra_svn::Bounds` for one client command tuple of at most `item_bytes`.
pub fn command_bounds(item_bytes: usize) -> Bounds {
  Bounds {
    item_bytes,
    word_bytes: LONGEST_WORD,
    depth: COMMAND_DEPTH,
    nodes: item_bytes.checked_div(PARSED_ITEM_BYTES).unwrap_or(0),
  }
}

/// The command that moves a session to another of its repository's paths.
/// Format: `serve.c`'s `main_commands`.
const REPARENT: &str = "reparent";

/// The command that begins a commit.
/// Format: `serve.c`'s `main_commands`.
const COMMIT: &str = "commit";

/// The command that ends an edit the client gives up, which ends the drop after a refusal.
/// Format: `editorp.c` 1205.
const ABORT_EDIT: &str = "abort-edit";

/// The word of a command's success, which also ends the drop after a refusal.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_response`; `editorp.c` 1206.
const SUCCESS: &str = "success";

/// The word of a command's failure.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_failure`.
const FAILURE: &str = "failure";

/// `SVN_ERR_UNSUPPORTED_FEATURE`: a commit the owner does not make yet.
/// Format: the miscellaneous category's start, 120,000 + 16 × 5,000 = 200,000, plus 7
/// (`svn_error_codes.h`).
const SVN_ERR_UNSUPPORTED_FEATURE: u32 = 200_007;

/// The words a commit the owner does not make yet is refused with.
/// Format: slates' own, `svnserve` having no such refusal.
const NOT_SERVED: &str = "This server does not make commits yet";

/// Commands of `svnserve`'s `main_commands` answered by the read module (`reads::answer` and
/// `reads::answer_lock_read`) that require repository read access (`serve.c` `must_have_access`).
/// Format: `serve.c`'s `main_commands` read-only verbs plus `get-lock` and `get-locks`.
const READ_COMMANDS: [&str; 18] = [
  "get-latest-rev",
  "get-dated-rev",
  "rev-proplist",
  "rev-prop",
  "check-path",
  "stat",
  "get-mergeinfo",
  "get-iprops",
  "get-dir",
  "get-locations",
  "get-file",
  "list",
  "get-location-segments",
  "get-deleted-rev",
  "log",
  "get-file-revs",
  "get-lock",
  "get-locks",
];

/// The bounds a connection keeps, each its caller's, derived from its shard's budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
  /// The most bytes one of the client's items may take.
  pub item_bytes: usize,
  /// The most bytes a report may hold.
  pub report_room: usize,
  /// The most nodes a drive holds open at once: the deepest path the repository holds, in names,
  /// and its root.
  pub most_open: usize,
}

/// What a connection reads after the session's establishment, handed over with every call.
#[derive(Debug)]
pub struct Sources<'s, R: ?Sized> {
  /// The repository's index (A-553).
  pub index: &'s Index,
  /// The repository's green: entries, texts, property lists and revision properties, and the names
  /// it gives new content.
  pub repository: &'s R,
  /// The repository's lock table (A-602), the one record of its locks: a commit's checks, the lock
  /// verbs and an update's drive all read it (A-656 continued (3)).
  pub locks: &'s LockTable,
  /// The owner's instant at this call, at which a lock is judged expired or not.
  pub now: AprTime,
  /// Who may do what in the repository.
  pub policy: Policy<'s>,
  /// Where a commit's new texts go, a window at a time (§4.17.1 rule 1; `commit::drive::TextSink`): the caller keeps a
  /// landed work's sealed texts and gives back every other one.
  pub texts: &'s dyn commit_drive::TextSink,
}

/// Who may do what in a repository, as its `svnserve.conf` and authorization file say
/// (`serve.c` 571-575 and 760-850), and the name its green goes by.
#[derive(Clone, Copy, Debug)]
pub struct Policy<'s> {
  /// What an anonymous session may do (`anon-access`).
  pub anonymous: authz::Access,
  /// What an authenticated session may do (`auth-access`).
  pub authenticated: authz::Access,
  /// The authorization rules and the name they know the repository by (`authz_repos_name`); `None`
  /// where the repository names no authorization file, which `svnserve` takes as every path
  /// allowed.
  pub authz: Option<(&'s Authz, &'s [u8])>,
  /// The green's name, which FSFS's messages name where they name its directory
  /// ([`commit_drive::Setup::filesystem`]).
  pub filesystem: &'s str,
}

/// What the caller begins a commit with ([`Connection::commit`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitStart {
  /// The transaction's name (§4.17.4 item 3.1), which FSFS's messages name.
  pub transaction: String,
  /// The owner's instant, at which locks are judged expired or not.
  pub now: AprTime,
  /// The most bytes the work's new texts and property lists may hold, with the deltas being read:
  /// the caller's, from its admission.
  pub room: usize,
}

/// The revision the owner made of an accepted work ([`Connection::committed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Made<'a> {
  /// The new revision.
  pub revision: Revision,
  /// Its date, `svn:date`, as Subversion writes one.
  pub date: &'a str,
  /// Its author, `svn:author`; `None` for an anonymous commit.
  pub author: Option<&'a str>,
  /// The post-commit hook's words where it failed (A-661), which the client shows as a warning.
  pub post_commit_error: Option<&'a str>,
}

/// Why the owner did not make an accepted commit ([`Connection::not_committed`]), each written as
/// `close-edit`'s failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Uncommitted {
  /// The owner's commit step refused the revision made of the work (A-655's [`StepRefusal`]): a
  /// revision committed since the drive's verdict, "Transaction out of date" (160028), as FSFS's
  /// commit answers a transaction whose base moved; the room; corrupt records.
  Step(StepRefusal),
  /// The daemon makes no commits yet, until the owner's step appends through the repository's logs
  /// (A-655 part 2b): `SVN_ERR_UNSUPPORTED_FEATURE` (200007), "This server does not make commits
  /// yet".
  NotServed,
  /// The owner's step refused the work for a reason of its own, which no FSFS commit meets (the
  /// repository's store not held on the shard, the shard's budget, its log's append; A-698): the
  /// Subversion error and the words it is answered with.
  Refused {
    /// The error's number.
    code: u32,
    /// Its words.
    message: String,
  },
}

/// What one call of [`Connection::receive`] made of the client's bytes, and what the caller does
/// next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Turn<'a> {
  /// The client's bytes end inside its next item: at least `needed` bytes from the input's start.
  NeedMore {
    /// How many bytes from the input's start the item needs at least.
    needed: usize,
  },
  /// The first `consumed` bytes of the input were taken and answered: call again with the rest.
  Took {
    /// The bytes taken.
    consumed: usize,
  },
  /// Output was written and none of the input taken (a drive's next steps, an answer's next slice,
  /// a command run again after its authentication): write the output, then call again with the
  /// same input.
  Wrote,
  /// A drive waits for a text's piece its repository reads asynchronously (C2 stage B part 2;
  /// [`reads::Repository::fetchable`]): write the output, fetch the piece and make it readable to the repository,
  /// then call again with the same input.
  Waiting(reads::Wanted),
  /// The client answered the greeting, `consumed` bytes: the caller resolves its URL and calls
  /// [`Connection::open`] or [`Connection::refuse`].
  Opened {
    /// The client's answer.
    open: ClientOpen<'a>,
    /// The bytes taken.
    consumed: usize,
  },
  /// The client chose CRAM-MD5: the caller gives the challenge's parts
  /// ([`Connection::challenge`]) or says it has none ([`Connection::challenge_failed`]).
  ChallengeNeeded {
    /// The bytes taken.
    consumed: usize,
  },
  /// The client's CRAM-MD5 response named `user`: the caller gives that user's key
  /// ([`Connection::key`]).
  KeyNeeded {
    /// The user, as the response named it.
    user: &'a [u8],
    /// The bytes taken.
    consumed: usize,
  },
  /// The client authenticated as `principal`, at the handshake's end or for one command: from here
  /// on every call hands over the repository's sources. After an authentication for one command,
  /// the next call runs the command again.
  Established {
    /// Who.
    principal: Principal,
    /// The bytes taken.
    consumed: usize,
  },
  /// The client asked for a commit, `consumed` bytes: the caller gives what it begins with
  /// ([`Connection::commit`]).
  CommitAsked {
    /// The bytes taken.
    consumed: usize,
  },
  /// The commit's drive waits for a hook `svnserve` runs inside the command it just took,
  /// `consumed` bytes (A-661): start-commit at `open-root`, pre-commit at `close-edit`. The caller
  /// runs it over the transaction ([`Connection::pending`]) and answers
  /// ([`Connection::answer_hook`]) before anything else.
  Hook {
    /// The hook.
    due: Due,
    /// The bytes taken.
    consumed: usize,
  },
  /// The commit's drive accepted its work at `close-edit`: the caller makes the work, then answers
  /// with the revision it made ([`Connection::committed`]) or refuses it
  /// ([`Connection::not_committed`]). `consumed` is 0 where the acceptance came of a hook's answer.
  Accepted {
    /// The work.
    work: Box<Work>,
    /// The bytes taken.
    consumed: usize,
  },
  /// The client asked for a lock verb, `consumed` bytes (A-693 part 2): the caller judges it
  /// ([`Connection::lock_verb`]), lands its entries, and reports their landing
  /// ([`Connection::locks_landed`]).
  LockAsked {
    /// The bytes taken.
    consumed: usize,
  },
  /// The client asked for a revision property change, `consumed` bytes, which passed its checks (A-702 part 2): the
  /// caller runs pre-revprop-change with `call` and goes on with its verdict
  /// ([`Connection::revision_property_hooked`]).
  RevisionPropertyHook {
    /// The pre-hook's call.
    call: Box<RevisionPropertyCall>,
    /// The bytes taken.
    consumed: usize,
  },
  /// The client asked for a command of `svnserve`'s set slates does not serve yet: it was answered
  /// "Unknown editor command" (210001), and the connection goes on.
  Unserved {
    /// The command's name.
    command: &'a str,
    /// The bytes taken.
    consumed: usize,
  },
}

/// What the connection waits on its client for, by which its caller learns each wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
  /// The handshake's answers, or an authentication's for one command.
  Handshake,
  /// A command, or the rest of one begun.
  Command,
  /// A report's commands.
  Report,
  /// Nothing from the client: an answer is being written (a drive, a long read's rest, a command
  /// run again), or the caller's own answer is awaited (a commit's start, a hook's answer, its
  /// work's verdict).
  Writing,
  /// The client's answer to `close-edit` or `abort-edit`.
  EditAnswer,
  /// A commit's editor commands, or the client's `abort-edit` after its refusal.
  Edit,
  /// Nothing more: the connection has ended.
  Ended,
}

/// Why the connection ends: nothing more is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
  /// The handshake's refusal.
  Handshake(handshake::Refused),
  /// The report's refusal, or the drive's writer's.
  Report(report::Refused),
  /// The client's bytes are no item within the bounds (the codec's refusal).
  Item(ItemError),
  /// An item that is no command, or a command's parameters `svnserve` refuses: "Malformed network
  /// data" (210004), on which `svnserve` ends the connection without a word.
  Malformed,
  /// Where `svnserve`'s process aborts on an assertion that fails: `get-file-revs` of a file whose
  /// first location the session may not read (A-613's eighth slice). It sets no malfunction
  /// handler, so Subversion's default aborts and the connection ends without a further word.
  Aborted,
  /// A call the connection does not take where it stands: the caller's error, not the client's.
  OutOfTurn,
  /// A call after the session's establishment without the repository's sources: the caller's error.
  NoSources,
  /// A repository whose root URL is no ancestor of the client's URL, or names no UTF-8 path once
  /// decoded: the caller's error.
  RootUrl,
}

/// How the client may authenticate, kept from the repository the caller named for the session's
/// URL for an authentication for one command.
#[derive(Clone, Debug)]
struct Mechanisms {
  /// The authentication realm.
  realm: Vec<u8>,
  /// The tunnel's user, where authenticated users may read (`EXTERNAL`).
  tunnel_user: Option<Vec<u8>>,
  /// Whether authenticated users may read and the repository holds their keys (`CRAM-MD5`).
  cram_md5: bool,
}

/// What the caller's answer to the client's URL settled, kept until the session is established.
#[derive(Clone, Debug)]
struct Resolved {
  /// The repository path the URL names.
  base: String,
  /// The repository's root URL, decoded.
  repository_url: String,
  /// How the client may authenticate.
  mechanisms: Mechanisms,
}

/// The established session, with the path its URL names now.
#[derive(Clone, Debug)]
struct Established {
  /// The session.
  session: Session,
  /// The repository path the session's URL names (`svnserve`'s `fs_path`), moved by `reparent`.
  base: String,
  /// The repository's UUID.
  uuid: String,
  /// The repository's root URL, decoded as `svn_path_uri_decode` decodes it, which a commit's copy
  /// sources must begin with (`serve.c` 1551).
  repository_url: String,
  /// How the client may authenticate for one command.
  mechanisms: Mechanisms,
  /// The rules the session's reads are judged by, with the principal they were compiled for; `None`
  /// until a read needs them ([`Established::reads_session`]).
  read_rules: Option<ReadRules>,
  /// Caller-supplied per-path read rules compiled from the server's `SvnPolicy`, taking precedence
  /// over `Policy::authz` when present ([`Connection::set_read_rules`]).
  policy_read_rules: Option<authz::PrincipalRules>,
  /// Caller-supplied per-path commit rules compiled from the server's `SvnPolicy`, taking
  /// precedence over `Policy::authz` during commit drives ([`Connection::set_commit_rules`]).
  policy_commit_rules: Option<commit_drive::CommitRules>,
}

/// A session's read rules and the principal they were compiled for (A-606): `svnserve` keeps one
/// compiled set per user and repository, so a principal's rules are compiled at the first read that
/// needs them and again only once an authentication has changed the principal.
#[derive(Clone, Debug)]
struct ReadRules {
  /// Whom they were compiled for.
  principal: Principal,
  /// The repository's rules for that principal; `None` where it names no authorization file, and
  /// then every path is readable.
  rules: Option<authz::PrincipalRules>,
}

impl ReadRules {
  /// The rules `policy`'s authorization file gives `principal`, compiled into `held` at the first
  /// call and again only where `held` was compiled for another principal, an authentication having
  /// changed it since; none where the repository names no authorization file.
  fn for_principal<'held>(
    held: &'held mut Option<Self>,
    principal: &Principal,
    policy: &Policy<'_>,
  ) -> Option<&'held authz::PrincipalRules> {
    if held
      .as_ref()
      .is_some_and(|compiled| compiled.principal != *principal)
    {
      *held = None;
    }
    let compiled = held.get_or_insert_with(|| {
      let user = authz::Principal::named(user_of(principal));
      Self {
        principal: principal.clone(),
        rules: policy
          .authz
          .map(|(rules_file, name)| rules_file.rules(name, user)),
      }
    });
    compiled.rules.as_ref()
  }
}

impl Established {
  /// The repository-wide access level `policy` grants the session's current principal.
  fn current_access(&self, policy: &Policy<'_>) -> authz::Access {
    match self.session.principal {
      Principal::Anonymous => policy.anonymous,
      Principal::User(_) => policy.authenticated,
    }
  }

  /// The session's one read rule ([`Connection::set_read_rules`] or [`ReadRules::for_principal`]),
  /// which the read commands, an update's target and the update's drive all judge paths by
  /// ([`authz::may_read`]).
  fn compiled_read_rules(&mut self, policy: &Policy<'_>) -> Option<&authz::PrincipalRules> {
    if self.policy_read_rules.is_some() {
      return self.policy_read_rules.as_ref();
    }
    ReadRules::for_principal(&mut self.read_rules, &self.session.principal, policy)
  }

  /// The session's active compiled read rules, if any (without recompiling from a `Policy`).
  fn active_read_rules(&self) -> Option<&authz::PrincipalRules> {
    if self.policy_read_rules.is_some() {
      return self.policy_read_rules.as_ref();
    }
    self
      .read_rules
      .as_ref()
      .filter(|compiled| compiled.principal == self.session.principal)
      .and_then(|compiled| compiled.rules.as_ref())
  }

  /// The session's effective policy-derived commit rules: explicit [`Self::policy_commit_rules`]
  /// when configured, else a read-guard wrapper around [`Self::policy_read_rules`] so denied read
  /// paths are never reachable through `open-file` / `apply-textdelta` / `COPY` even when a caller
  /// configured read rules alone.
  fn effective_commit_rules(&self) -> Option<commit_drive::CommitRules> {
    self.policy_commit_rules.clone().or_else(|| {
      self
        .policy_read_rules
        .clone()
        .map(commit_drive::CommitRules::from_read_guard)
    })
  }

  /// How the client may authenticate for one command needing `level`, as `must_have_access` finds
  /// it (`serve.c` 829-834, `send_mechs` with a username needed): `None` where the session already
  /// has a user, where authenticated users lack `level`, or where the session kept no way in;
  /// else `EXTERNAL` for the tunnel's user and `CRAM-MD5` where the repository holds keys, never
  /// `ANONYMOUS`.
  fn mechanisms_for(
    &self,
    policy: &Policy<'_>,
    level: authz::Access,
  ) -> Option<CommandMechanisms<'_>> {
    if self.session.principal != Principal::Anonymous {
      return None;
    }
    let allowed = policy.authenticated >= level;
    let kept = &self.mechanisms;
    let mechanisms = CommandMechanisms {
      realm: &kept.realm,
      tunnel_user: kept.tunnel_user.as_deref().filter(|_| allowed),
      cram_md5: kept.cram_md5 && allowed,
    };
    (mechanisms.tunnel_user.is_some() || mechanisms.cram_md5).then_some(mechanisms)
  }

  /// Where the session's authentication stands for a read's path check: the client could
  /// authenticate for read access ([`Established::mechanisms_for`]), or nothing can be asked.
  fn reads_authentication(&self, policy: &Policy<'_>) -> reads::Authentication {
    if self.mechanisms_for(policy, authz::Access::Read).is_some() {
      reads::Authentication::Available
    } else {
      reads::Authentication::Settled
    }
  }

  /// The session the read commands run in: the path the session's URL names, the repository's
  /// UUID, what the client takes, the session's one read rule, and where its `authentication`
  /// stands.
  fn reads_session(
    &mut self,
    policy: &Policy<'_>,
    authentication: reads::Authentication,
  ) -> reads::Session<'_> {
    let authz = if self.policy_read_rules.is_some() {
      self.policy_read_rules.as_ref()
    } else {
      ReadRules::for_principal(&mut self.read_rules, &self.session.principal, policy)
    };
    reads::Session {
      base: &self.base,
      uuid: &self.uuid,
      capabilities: self.session.capabilities,
      authz,
      authentication,
    }
  }
}

/// The user `principal` names, as an authorization file's rules match it: none for an anonymous
/// one.
fn user_of(principal: &Principal) -> Option<&[u8]> {
  match principal {
    Principal::Anonymous => None,
    Principal::User(name) => Some(name.as_slice()),
  }
}

/// Internal commit start pairing caller [`CommitStart`] with its derived `meta_room` so both travel
/// together across [`Interrupted::Commit`], `begin_commit`, and `call_commit`.
#[derive(Debug)]
struct CommitBegin {
  /// Caller-supplied transaction name, instant, and text/property room.
  start: CommitStart,
  /// Metadata room for non-`svn:author` revision properties and compact presented lock tokens.
  meta_room: usize,
}

/// A command an authentication for it interrupted, run again once the client is established.
#[derive(Debug)]
enum Interrupted {
  /// `commit`: its item, and what the caller began it with.
  Commit {
    /// The item.
    command: Vec<u8>,
    /// The caller's start and metadata room.
    begin: CommitBegin,
  },
  /// A report command (`update`, `status`, `switch`, `diff`): its kind and item.
  Report {
    /// Which report command was interrupted.
    kind: RequestKind,
    /// The item.
    command: Vec<u8>,
  },
  /// A replay command (`replay`, `replay-range`): its item.
  Replay {
    /// The item.
    command: Vec<u8>,
  },
  /// A read that checks its path first (`get-file`, `get-dir`, `check-path`, `stat`, `get-iprops`,
  /// `list`): its item.
  Read {
    /// The item.
    command: Vec<u8>,
  },
  /// A lock verb (A-693 part 2): its item.
  Lock {
    /// The item.
    command: Vec<u8>,
  },
  /// A revision property's change (A-702): its item.
  RevisionProperty {
    /// The item.
    command: Vec<u8>,
  },
}

/// Where the connection stands.
enum Phase {
  /// The handshake runs.
  Handshake(Box<handshake::Server>),
  /// Between commands.
  Commands(Box<Established>),
  /// A read's answer has more to write.
  Streaming(Box<Established>, Box<Stream>),
  /// A report command's exchange runs.
  Reporting(Box<Established>, Box<Exchange>),
  /// `commit` was read, its item kept: the caller's start is awaited.
  CommitAsked(Box<Established>, Vec<u8>),
  /// An authentication for one command runs.
  Authenticating(Box<Established>, Box<handshake::Server>, Box<Interrupted>),
  /// An authentication for one command ended: the command runs again at the next call.
  Resuming(Box<Established>, Box<Interrupted>),
  /// A commit's drive takes the client's editor commands.
  Committing(Box<Established>, Box<Drive>),
  /// A commit's drive waits for a hook's answer, the caller's.
  Hooked(Box<Established>, Box<Drive>),
  /// A commit's work was accepted: the caller's verdict is awaited.
  Accepted(Box<Established>),
  /// A commit's work was refused at `close-edit`: the client's commands are dropped until its
  /// `abort-edit` or `success`.
  Dropping(Box<Established>),
  /// A lock verb was read, its item kept, and whether the client has just authenticated for it: the
  /// caller's judging is awaited ([`Connection::lock_verb`]).
  LockAsked(Box<Established>, Vec<u8>, bool),
  /// A lock verb passed its access checks, its pre-hooks with the caller: their verdicts are awaited
  /// ([`Connection::lock_judged`]; A-730).
  LockHooking(Box<Established>, Box<locks::Hooking>),
  /// A lock verb was judged, its entries with the caller: their landing is awaited
  /// ([`Connection::locks_landed`]).
  Locking(Box<Established>, Box<locks::Pending>),
  /// A lock verb's paths are answered, its post-hook with the caller: its verdict is awaited
  /// ([`Connection::locks_finished`]; A-730).
  LockFinishing(Box<Established>, Box<locks::Pending>),
  /// A revision property change passed its checks, its hooks or record with the caller (A-702 part 2;
  /// [`Connection::revision_property_hooked`]).
  RevisionProperty(Box<Established>, Box<revprops::Pending>),
  /// A replay's answer has more to write (A-703).
  Replaying(Box<Established>, Box<replays::Replaying>),
  /// The connection has ended.
  Ended,
}

impl std::fmt::Debug for Phase {
  /// The phase's name: a drive holds the work being read, which is no one's to print.
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(match self {
      Self::Handshake(_) => "Handshake",
      Self::Commands(_) => "Commands",
      Self::Streaming(..) => "Streaming",
      Self::Reporting(..) => "Reporting",
      Self::CommitAsked(..) => "CommitAsked",
      Self::Authenticating(..) => "Authenticating",
      Self::Resuming(..) => "Resuming",
      Self::Committing(..) => "Committing",
      Self::Hooked(..) => "Hooked",
      Self::Accepted(_) => "Accepted",
      Self::Dropping(_) => "Dropping",
      Self::LockAsked(..) => "LockAsked",
      Self::LockHooking(..) => "LockHooking",
      Self::Locking(..) => "Locking",
      Self::LockFinishing(..) => "LockFinishing",
      Self::RevisionProperty(..) => "RevisionProperty",
      Self::Replaying(..) => "Replaying",
      Self::Ended => "Ended",
    })
  }
}

/// One connection's server side (module documentation).
#[derive(Debug)]
pub struct Connection {
  /// Where it stands.
  phase: Phase,
  /// Its bounds.
  limits: Limits,
  /// The client's URL, from its answer to the greeting until the caller resolves it.
  url: Vec<u8>,
  /// What the caller's answer to the URL settled, until the session is established.
  resolved: Option<Resolved>,
  /// The last refusal a commit's drive answered, described, until its caller takes it for its log
  /// ([`Connection::take_drive_refused`]).
  drive_refused: Option<String>,
  /// Per-path read rules set before establishment, moved into [`Established::policy_read_rules`].
  pending_read_rules: Option<authz::PrincipalRules>,
  /// Per-path commit rules set before establishment, moved into [`Established::policy_commit_rules`].
  pending_commit_rules: Option<commit_drive::CommitRules>,
  /// Whether the underlying transport is a loopback link (derived from socket address).
  is_loopback: bool,
  /// Derived copy-slice step size for delta window reads and piece writes (`copy_slice_bytes`).
  copy_step: Option<usize>,
}

impl Connection {
  /// A connection whose greeting is appended to `out`.
  ///
  /// # Errors
  /// None in practice: the greeting's words are the grammar's.
  pub fn new(limits: Limits, out: &mut Vec<u8>) -> Result<Self, Refused> {
    let server = handshake::Server::new(limits.item_bytes, out).map_err(Refused::Handshake)?;
    Ok(Self {
      phase: Phase::Handshake(Box::new(server)),
      limits,
      url: Vec::new(),
      resolved: None,
      drive_refused: None,
      pending_read_rules: None,
      pending_commit_rules: None,
      is_loopback: false,
      copy_step: None,
    })
  }

  /// Configures whether the underlying transport is a loopback link (derived from the accepted
  /// socket's local address). Loopback links send uncompressed `svndiff0`; non-loopback links use
  /// `svndiff2` + LZ4 when the client advertises `accepts_svndiff2`.
  pub fn set_loopback(&mut self, is_loopback: bool) {
    self.is_loopback = is_loopback;
  }

  /// Configures the derived copy-slice step size (`copy_slice_bytes`) used by report and replay
  /// drives for delta reads and piece writes.
  pub fn set_copy_step(&mut self, copy_step: usize) {
    self.copy_step = Some(copy_step.max(1));
  }

  /// Sets or clears caller-supplied per-path read rules for this session (`SvnPolicy` compiled via
  /// [`authz::PrincipalRules::from_read_rules`]). When `Some`, every read, report, replay, and
  /// revision-property path check uses these rules instead of `Policy::authz`.
  pub fn set_read_rules(&mut self, rules: Option<authz::PrincipalRules>) {
    match self.established_mut() {
      Some(established) => established.policy_read_rules = rules,
      None => self.pending_read_rules = rules,
    }
  }

  /// Whether caller-supplied per-path read and commit rules are currently installed on the
  /// established session (becomes `false` on initial establishment or mid-session re-auth until
  /// the caller refreshes them).
  pub fn has_policy_rules(&self) -> bool {
    match &self.phase {
      Phase::Handshake(_) | Phase::Ended => false,
      Phase::Commands(established)
      | Phase::Streaming(established, _)
      | Phase::Replaying(established, _)
      | Phase::Reporting(established, _)
      | Phase::CommitAsked(established, _)
      | Phase::Authenticating(established, _, _)
      | Phase::Resuming(established, _)
      | Phase::Committing(established, _)
      | Phase::Hooked(established, _)
      | Phase::Accepted(established)
      | Phase::Dropping(established)
      | Phase::LockAsked(established, _, _)
      | Phase::LockHooking(established, _)
      | Phase::Locking(established, _)
      | Phase::LockFinishing(established, _)
      | Phase::RevisionProperty(established, _) => {
        established.policy_read_rules.is_some() && established.policy_commit_rules.is_some()
      }
    }
  }

  /// Peeks at upcoming non-HEAD file text identities from an active report exchange so the server
  /// can batch-prefetch them from the changeset store.
  pub fn upcoming_texts(
    &self,
    max_items: usize,
    max_bytes: u64,
  ) -> Vec<crate::index::ContentIdentity> {
    match &self.phase {
      Phase::Reporting(_, exchange) => exchange.upcoming_texts(max_items, max_bytes),
      _ => Vec::new(),
    }
  }

  /// Peeks at upcoming file text identities from an active report exchange in exact DFS traversal
  /// order across subdirectories using `index`.
  pub fn upcoming_texts_with_index(
    &self,
    index: &crate::index::Index,
    max_items: usize,
    max_bytes: u64,
  ) -> Vec<crate::index::ContentIdentity> {
    match &self.phase {
      Phase::Reporting(_, exchange) => {
        exchange.upcoming_texts_with_index(index, max_items, max_bytes)
      }
      _ => Vec::new(),
    }
  }

  /// Peeks at upcoming non-resident file text identities from an active report exchange via
  /// `index`, respecting the session's active read rules and skipping identities matching `skip`
  /// for 1-deep double-buffered prefetch.
  pub fn upcoming_texts_filtered(
    &self,
    index: &crate::index::Index,
    max_items: usize,
    max_bytes: u64,
    skip: impl Fn(&crate::index::ContentIdentity) -> bool,
  ) -> Vec<crate::index::ContentIdentity> {
    match &self.phase {
      Phase::Reporting(established, exchange) => exchange.upcoming_texts_filtered(
        index,
        established.active_read_rules(),
        (max_items, max_bytes),
        skip,
      ),
      _ => Vec::new(),
    }
  }

  /// Non-vacuity counter: unchanged persistent B-tree subtrees skipped by the active report drive.
  pub fn dir_diff_skips(&self) -> u64 {
    match &self.phase {
      Phase::Reporting(_, exchange) => exchange.dir_diff_skips(),
      _ => 0,
    }
  }

  /// Non-vacuity counter: directory diff entries materialized by the active report drive.
  pub fn dir_diff_entries(&self) -> u64 {
    match &self.phase {
      Phase::Reporting(_, exchange) => exchange.dir_diff_entries(),
      _ => 0,
    }
  }

  /// Sets or clears caller-supplied per-path commit rules for this session (live `SvnPolicy`
  /// compiled into [`commit_drive::CommitRules`]), also updating any in-flight commit drive so
  /// mid-edit policy revocations take effect on the very next editor command.
  pub fn set_commit_rules(&mut self, rules: Option<commit_drive::CommitRules>) {
    if let Phase::Committing(_, drive) | Phase::Hooked(_, drive) = &mut self.phase {
      drive.set_rules(rules.clone());
    }
    match self.established_mut() {
      Some(established) => established.policy_commit_rules = rules,
      None => self.pending_commit_rules = rules,
    }
  }

  /// Mutable access to the established session, when past the handshake and not ended.
  fn established_mut(&mut self) -> Option<&mut Established> {
    match &mut self.phase {
      Phase::Commands(established)
      | Phase::Streaming(established, _)
      | Phase::Replaying(established, _)
      | Phase::Reporting(established, _)
      | Phase::CommitAsked(established, _)
      | Phase::Authenticating(established, _, _)
      | Phase::Resuming(established, _)
      | Phase::Committing(established, _)
      | Phase::Hooked(established, _)
      | Phase::Accepted(established)
      | Phase::Dropping(established)
      | Phase::LockAsked(established, _, _)
      | Phase::LockHooking(established, _)
      | Phase::Locking(established, _)
      | Phase::LockFinishing(established, _)
      | Phase::RevisionProperty(established, _) => Some(established),
      Phase::Handshake(_) | Phase::Ended => None,
    }
  }

  /// What the connection waits on its client for now.
  pub fn waiting(&self) -> Waiting {
    match &self.phase {
      Phase::Handshake(_) | Phase::Authenticating(..) => Waiting::Handshake,
      Phase::Commands(_) => Waiting::Command,
      Phase::Streaming(..)
      | Phase::Replaying(..)
      | Phase::CommitAsked(..)
      | Phase::Resuming(..)
      | Phase::Hooked(..)
      | Phase::Accepted(_)
      | Phase::LockAsked(..)
      | Phase::LockHooking(..)
      | Phase::Locking(..)
      | Phase::LockFinishing(..)
      | Phase::RevisionProperty(..) => Waiting::Writing,
      Phase::Reporting(_, exchange) => match exchange.awaiting() {
        Awaiting::Report => Waiting::Report,
        Awaiting::Drive => Waiting::Writing,
        Awaiting::Answer => Waiting::EditAnswer,
        Awaiting::Nothing => Waiting::Command,
      },
      Phase::Committing(..) | Phase::Dropping(_) => Waiting::Edit,
      Phase::Ended => Waiting::Ended,
    }
  }

  /// Whether a read's answer is under way over many calls: a read streaming, a replay, or a report command's exchange
  /// (A-749, §4.17.1 "A fetch's answer" rule 4: the caller holds the records it began on until it ends).
  pub fn fetching(&self) -> bool {
    matches!(
      self.phase,
      Phase::Streaming(..) | Phase::Replaying(..) | Phase::Reporting(..)
    )
  }

  /// Whether this connection is actively driving a report edit (`Phase::Reporting(_, exchange)`
  /// with `exchange.is_driving()`), meaning any mid-edit abort must send `( abort-edit ( ) ) ` and
  /// complete the client edit reply handshake before emitting a terminal failure.
  pub fn in_report_drive(&self) -> bool {
    matches!(&self.phase, Phase::Reporting(_, exchange) if exchange.is_driving())
  }

  /// The established session state, once the client has authenticated and before the connection ends.
  fn established_ref(&self) -> Option<&Established> {
    match &self.phase {
      Phase::Commands(established)
      | Phase::Streaming(established, _)
      | Phase::Replaying(established, _)
      | Phase::Reporting(established, _)
      | Phase::CommitAsked(established, _)
      | Phase::Authenticating(established, _, _)
      | Phase::Resuming(established, _)
      | Phase::Committing(established, _)
      | Phase::Hooked(established, _)
      | Phase::Accepted(established)
      | Phase::Dropping(established)
      | Phase::LockAsked(established, _, _)
      | Phase::LockHooking(established, _)
      | Phase::Locking(established, _)
      | Phase::LockFinishing(established, _)
      | Phase::RevisionProperty(established, _) => Some(established),
      Phase::Handshake(_) | Phase::Ended => None,
    }
  }

  /// The established session, once the client has authenticated.
  pub fn session(&self) -> Option<&Session> {
    self.established_ref().map(|e| &e.session)
  }

  /// The repository path the session's URL currently names (`"/"` or `"/trunk/..."`), updated
  /// canonically by `reparent`.
  pub fn base_path(&self) -> Option<&str> {
    self.established_ref().map(|e| e.base.as_str())
  }

  /// The session's currently active compiled per-path read rules, if any.
  pub fn read_rules(&self) -> Option<&authz::PrincipalRules> {
    self
      .established_ref()
      .and_then(Established::active_read_rules)
  }

  /// Goes on with `input`, the client's bytes not yet taken, appending to `out` within `budget`;
  /// from the session's establishment on, with the repository's `sources`.
  ///
  /// # Errors
  /// [`Refused`] for client bytes that end the connection, and for the caller's own errors: a call
  /// out of turn (where a commit's start, a hook's answer or its work's verdict is awaited, or
  /// after the end), or one without sources, which ends the connection.
  pub fn receive<'a, R>(
    &mut self,
    sources: Option<&Sources<'_, R>>,
    input: &'a [u8],
    out: &mut Vec<u8>,
    budget: Budget,
  ) -> Result<Turn<'a>, Refused>
  where
    R: reads::Repository + commit_drive::Green + ?Sized,
  {
    if matches!(
      self.phase,
      Phase::CommitAsked(..)
        | Phase::Hooked(..)
        | Phase::Accepted(_)
        | Phase::LockAsked(..)
        | Phase::LockHooking(..)
        | Phase::Locking(..)
        | Phase::LockFinishing(..)
        | Phase::RevisionProperty(..)
        | Phase::Ended
    ) {
      return Err(Refused::OutOfTurn);
    }
    match std::mem::replace(&mut self.phase, Phase::Ended) {
      Phase::Handshake(server) => self.handshake(server, input, out),
      Phase::Authenticating(established, server, interrupted) => {
        self.authenticating(established, server, interrupted, input, out)
      }
      phase => {
        let sources = sources.ok_or(Refused::NoSources)?;
        self.established(phase, sources, input, out, budget)
      }
    }
  }

  /// Answers the client's URL with `repository`, which names the root of the repository holding it
  /// (`svnserve`'s `find_repos`): the authentication request, or "No access allowed to this
  /// repository" and the connection's end.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless the client's answer was just read; [`Refused::RootUrl`] for a
  /// root that is no ancestor of the client's URL, or names no UTF-8 path once decoded.
  pub fn open(
    &mut self,
    repository: &Repository<'_>,
    out: &mut Vec<u8>,
  ) -> Result<Access, Refused> {
    let Phase::Handshake(server) = &mut self.phase else {
      return Err(Refused::OutOfTurn);
    };
    let url = std::str::from_utf8(&self.url).map_err(|_| Refused::RootUrl)?;
    let base = repository_path(repository.root_url, url).map_err(|_| Refused::RootUrl)?;
    let repository_url = decoded_url(repository.root_url).ok_or(Refused::RootUrl)?;
    let access = server.open(repository, out).map_err(Refused::Handshake)?;
    match access {
      Access::Asked => {
        self.resolved = Some(Resolved {
          base,
          repository_url,
          mechanisms: Mechanisms {
            realm: repository.realm.to_vec(),
            tunnel_user: repository.tunnel_user.map(<[u8]>::to_vec),
            cram_md5: repository.cram_md5,
          },
        });
      }
      Access::Denied => self.phase = Phase::Ended,
    }
    Ok(access)
  }

  /// Answers the client's URL with the command failure `unserved`; the connection ends.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless the client's answer was just read.
  pub fn refuse(&mut self, unserved: Unserved<'_>, out: &mut Vec<u8>) -> Result<(), Refused> {
    let Phase::Handshake(server) = &mut self.phase else {
      return Err(Refused::OutOfTurn);
    };
    server.refuse(unserved, out).map_err(Refused::Handshake)?;
    self.phase = Phase::Ended;
    Ok(())
  }

  /// Sends the CRAM-MD5 challenge `<nonce.time@host>`, its parts the caller's.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless the client just chose CRAM-MD5.
  pub fn challenge(
    &mut self,
    nonce: u64,
    time_micros: i64,
    host: &CStr,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused> {
    self
      .authenticator()?
      .challenge(nonce, time_micros, host, out)
      .map_err(Refused::Handshake)
  }

  /// Fails the CRAM-MD5 attempt the client just chose: no challenge could be made.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless the client just chose CRAM-MD5.
  pub fn challenge_failed(&mut self, out: &mut Vec<u8>) -> Result<(), Refused> {
    self
      .authenticator()?
      .challenge_failed(out)
      .map_err(Refused::Handshake)
  }

  /// Verifies the CRAM-MD5 response with the named user's key, `None` where the repository holds
  /// none: established, the session's commands follow, or the command the authentication was for
  /// runs again at the next call.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless a response naming a user was just read.
  pub fn key(&mut self, key: Option<&CramKey>, out: &mut Vec<u8>) -> Result<Verdict, Refused> {
    match std::mem::replace(&mut self.phase, Phase::Ended) {
      Phase::Handshake(mut server) => match server.key(key, out) {
        Ok(Verdict::Established(principal)) => {
          self.establish(&server)?;
          Ok(Verdict::Established(principal))
        }
        other => {
          self.phase = Phase::Handshake(server);
          other.map_err(Refused::Handshake)
        }
      },
      Phase::Authenticating(established, mut server, interrupted) => match server.key(key, out) {
        Ok(Verdict::Established(principal)) => {
          self.authenticated(established, &server, interrupted)?;
          Ok(Verdict::Established(principal))
        }
        other => {
          self.phase = Phase::Authenticating(established, server, interrupted);
          other.map_err(Refused::Handshake)
        }
      },
      other => {
        self.phase = other;
        Err(Refused::OutOfTurn)
      }
    }
  }

  /// Verifies the CRAM-MD5 response against `account`, binding its canonical principal and
  /// refusing unauthorized principals with `SVN_ERR_RA_NOT_AUTHORIZED` only after the digest
  /// verifies.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless a response naming a user was just read.
  pub fn key_as(
    &mut self,
    account: Option<CramAccount<'_>>,
    out: &mut Vec<u8>,
  ) -> Result<CramVerdict, Refused> {
    match std::mem::replace(&mut self.phase, Phase::Ended) {
      Phase::Handshake(mut server) => match server.key_as(account, out) {
        Ok(CramVerdict::Established(principal)) => {
          self.establish(&server)?;
          Ok(CramVerdict::Established(principal))
        }
        Ok(CramVerdict::Denied(principal)) => Ok(CramVerdict::Denied(principal)),
        other => {
          self.phase = Phase::Handshake(server);
          other.map_err(Refused::Handshake)
        }
      },
      Phase::Authenticating(established, mut server, interrupted) => {
        match server.key_as(account, out) {
          Ok(CramVerdict::Established(principal)) => {
            self.authenticated(established, &server, interrupted)?;
            Ok(CramVerdict::Established(principal))
          }
          Ok(CramVerdict::Denied(principal)) => Ok(CramVerdict::Denied(principal)),
          other => {
            self.phase = Phase::Authenticating(established, server, interrupted);
            other.map_err(Refused::Handshake)
          }
        }
      }
      other => {
        self.phase = other;
        Err(Refused::OutOfTurn)
      }
    }
  }

  /// Appends a typed command failure `( failure ( ( code message "" 0 ) ) )` and ends the
  /// connection, so a fatal repository failure (such as an unrecovered store) reaches the client
  /// cleanly instead of dropping the socket.
  ///
  /// # Errors
  /// [`Refused::Item`] if encoding the failure fails.
  pub fn fail_command(
    &mut self,
    code: u32,
    message: &str,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused> {
    self.phase = Phase::Ended;
    write_failure(&[(code, message.to_owned())], out)
  }

  /// Begins the commit the client asked for ([`Turn::CommitAsked`]) with `start`, through A-655's
  /// entry point as `serve.c` `commit` begins it: its answer appended to `out`, after which the
  /// drive takes the client's editor commands; or an authentication for write asked first, the
  /// session anonymous and the client able to authenticate; or the commit refused and over.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless the client just asked for a commit; [`Refused::Malformed`] for
  /// parameters `svnserve` cannot read, which end the connection.
  pub fn commit<R>(
    &mut self,
    start: CommitStart,
    sources: &Sources<'_, R>,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused>
  where
    R: ?Sized,
  {
    let meta_room = start.room;
    self.commit_with_meta_room(start, meta_room, sources, out)
  }

  /// Begins the commit the client asked for ([`Turn::CommitAsked`]) with `start` and an explicit
  /// metadata room `meta_room` for non-`svn:author` revision properties and compact presented lock
  /// tokens (`A-947` Round-25 `R24-W3`), keeping pending texts and node property lists bounded by
  /// `start.room`.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless the client just asked for a commit; [`Refused::Malformed`] for
  /// parameters `svnserve` cannot read, which end the connection.
  pub fn commit_with_meta_room<R>(
    &mut self,
    start: CommitStart,
    meta_room: usize,
    sources: &Sources<'_, R>,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused>
  where
    R: ?Sized,
  {
    let (established, command) = match std::mem::replace(&mut self.phase, Phase::Ended) {
      Phase::CommitAsked(established, command) => (established, command),
      other => {
        self.phase = other;
        return Err(Refused::OutOfTurn);
      }
    };
    let begin = CommitBegin { start, meta_room };
    self.begin_commit(established, command, begin, false, &sources.policy, out)
  }

  /// The last refusal a commit's drive answered, described (its typed cause, or the errors a hook or the caller refused
  /// with), once: the client is told Subversion's words alone, so the caller logs this (main's finding of 2026-11-24,
  /// the Linux matrix's bare "Corrupt").
  pub fn take_drive_refused(&mut self) -> Option<String> {
    self.drive_refused.take()
  }

  /// The transaction a due hook runs over (A-661): its name, base, revision properties, rows and
  /// contents so far, as the drive holds them; none unless a hook's answer is awaited.
  pub fn pending(&self) -> Option<Pending<'_>> {
    match &self.phase {
      Phase::Hooked(_, drive) => Some(drive.pending()),
      _ => None,
    }
  }

  /// Answers the hook the drive waits for: `Ok` lets the command go on; `Err` holds the hook's
  /// failure, outermost first, written as the command's failure, after which the client's commands
  /// are dropped until its `abort-edit` or `success` (A-655's [`Drive::resume`]). The turn is the
  /// drive's next step's, none of the client's input taken: [`Turn::Took`] with nothing consumed,
  /// or [`Turn::Accepted`] where pre-commit's answer let `close-edit`'s verdict accept the work.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless a hook's answer is awaited; [`Refused::Item`] where the failure
  /// cannot be written.
  pub fn answer_hook<R>(
    &mut self,
    answer: Result<(), Vec<(u32, String)>>,
    sources: &Sources<'_, R>,
    out: &mut Vec<u8>,
  ) -> Result<Turn<'static>, Refused>
  where
    R: commit_drive::Green + ?Sized,
  {
    let (established, mut drive) = match std::mem::replace(&mut self.phase, Phase::Ended) {
      Phase::Hooked(established, drive) => (established, drive),
      other => {
        self.phase = other;
        return Err(Refused::OutOfTurn);
      }
    };
    let step = drive
      .resume(
        sources.index,
        sources.repository,
        sources.locks,
        sources.texts,
        answer,
        out,
      )
      .map_err(Refused::Item)?;
    self.stepped(established, drive, step, 0)
  }

  /// Answers the accepted commit with the revision the owner made of it (`serve.c` 1555-1577,
  /// [`commit_drive::write_commit_info`]): `close-edit`'s success, the trivial auth request, then
  /// the revision, its date, its author and the post-commit hook's words; the session's commands
  /// follow.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless a work was just accepted.
  pub fn committed(&mut self, made: &Made<'_>, out: &mut Vec<u8>) -> Result<(), Refused> {
    let established = match std::mem::replace(&mut self.phase, Phase::Ended) {
      Phase::Accepted(established) => established,
      other => {
        self.phase = other;
        return Err(Refused::OutOfTurn);
      }
    };
    commit_drive::write_commit_info(
      made.revision,
      made.date,
      made.author,
      made.post_commit_error,
      out,
    )
    .map_err(Refused::Item)?;
    self.phase = Phase::Commands(established);
    Ok(())
  }

  /// Refuses the accepted commit with `failure`, written as `close-edit`'s failure
  /// (`editorp.c` 1149-1174); the client's commands are then read and dropped until its
  /// `abort-edit` or `success` (1193-1208), and the session's commands follow.
  ///
  /// # Errors
  /// [`Refused::OutOfTurn`] unless a work was just accepted.
  pub fn not_committed(&mut self, failure: &Uncommitted, out: &mut Vec<u8>) -> Result<(), Refused> {
    let established = match std::mem::replace(&mut self.phase, Phase::Ended) {
      Phase::Accepted(established) => established,
      other => {
        self.phase = other;
        return Err(Refused::OutOfTurn);
      }
    };
    let errors = match failure {
      Uncommitted::Step(refusal) => vec![(refusal.subversion_code(), refusal.message())],
      Uncommitted::NotServed => vec![(SVN_ERR_UNSUPPORTED_FEATURE, NOT_SERVED.to_owned())],
      Uncommitted::Refused { code, message } => vec![(*code, message.clone())],
    };
    write_failure(&errors, out)?;
    self.phase = Phase::Dropping(established);
    Ok(())
  }

  /// The handshake or the authentication for one command, whichever runs: the CRAM-MD5 calls'
  /// server.
  fn authenticator(&mut self) -> Result<&mut handshake::Server, Refused> {
    match &mut self.phase {
      Phase::Handshake(server) | Phase::Authenticating(_, server, _) => Ok(server.as_mut()),
      _ => Err(Refused::OutOfTurn),
    }
  }

  /// A phase of the established session, on, with the repository's sources.
  fn established<'a, R>(
    &mut self,
    phase: Phase,
    sources: &Sources<'_, R>,
    input: &'a [u8],
    out: &mut Vec<u8>,
    budget: Budget,
  ) -> Result<Turn<'a>, Refused>
  where
    R: reads::Repository + commit_drive::Green + ?Sized,
  {
    match phase {
      Phase::Commands(established) => self.command(established, sources, input, out),
      Phase::Streaming(established, stream) => {
        self.stream(established, stream, sources, out, budget)
      }
      Phase::Replaying(established, replaying) => {
        self.replaying(established, replaying, sources, out, budget)
      }
      Phase::Reporting(established, exchange) => {
        self.exchange(established, exchange, sources, input, out, budget)
      }
      Phase::Resuming(established, interrupted) => {
        self.resume(established, *interrupted, sources, out)
      }
      Phase::Committing(established, drive) => {
        self.editing(established, drive, sources, input, out)
      }
      Phase::Dropping(established) => self.dropping(established, input),
      Phase::Handshake(_)
      | Phase::Authenticating(..)
      | Phase::CommitAsked(..)
      | Phase::Hooked(..)
      | Phase::Accepted(_)
      | Phase::LockAsked(..)
      | Phase::LockHooking(..)
      | Phase::Locking(..)
      | Phase::LockFinishing(..)
      | Phase::RevisionProperty(..)
      | Phase::Ended => Err(Refused::OutOfTurn),
    }
  }

  /// The handshake's next step.
  fn handshake<'a>(
    &mut self,
    mut server: Box<handshake::Server>,
    input: &'a [u8],
    out: &mut Vec<u8>,
  ) -> Result<Turn<'a>, Refused> {
    let turn = match server.receive(input, out).map_err(Refused::Handshake)? {
      handshake::Progress::Established {
        principal,
        consumed,
      } => {
        self.establish(&server)?;
        return Ok(Turn::Established {
          principal,
          consumed,
        });
      }
      handshake::Progress::NeedMore { needed } => Turn::NeedMore { needed },
      handshake::Progress::Opened { open, consumed } => {
        self.url = open.url.to_vec();
        Turn::Opened { open, consumed }
      }
      handshake::Progress::ChallengeNeeded { consumed } => Turn::ChallengeNeeded { consumed },
      handshake::Progress::KeyNeeded { user, consumed } => Turn::KeyNeeded { user, consumed },
      handshake::Progress::Failed { consumed, .. } => Turn::Took { consumed },
    };
    self.phase = Phase::Handshake(server);
    Ok(turn)
  }

  /// The session established: its commands follow at the path the client's URL named.
  fn establish(&mut self, server: &handshake::Server) -> Result<(), Refused> {
    let session = server.session().cloned().ok_or(Refused::OutOfTurn)?;
    let resolved = self.resolved.take().ok_or(Refused::OutOfTurn)?;
    let uuid = String::from_utf8_lossy(&session.uuid).into_owned();
    self.phase = Phase::Commands(Box::new(Established {
      session,
      base: resolved.base,
      uuid,
      repository_url: resolved.repository_url,
      mechanisms: resolved.mechanisms,
      read_rules: None,
      policy_read_rules: self.pending_read_rules.take(),
      policy_commit_rules: self.pending_commit_rules.take(),
    }));
    Ok(())
  }

  /// An authentication for one command's next step.
  fn authenticating<'a>(
    &mut self,
    established: Box<Established>,
    mut server: Box<handshake::Server>,
    interrupted: Box<Interrupted>,
    input: &'a [u8],
    out: &mut Vec<u8>,
  ) -> Result<Turn<'a>, Refused> {
    let turn = match server.receive(input, out).map_err(Refused::Handshake)? {
      handshake::Progress::Established {
        principal,
        consumed,
      } => {
        self.authenticated(established, &server, interrupted)?;
        return Ok(Turn::Established {
          principal,
          consumed,
        });
      }
      handshake::Progress::NeedMore { needed } => Turn::NeedMore { needed },
      handshake::Progress::ChallengeNeeded { consumed } => Turn::ChallengeNeeded { consumed },
      handshake::Progress::KeyNeeded { user, consumed } => Turn::KeyNeeded { user, consumed },
      handshake::Progress::Failed { consumed, .. } => Turn::Took { consumed },
      handshake::Progress::Opened { .. } => return Err(Refused::OutOfTurn),
    };
    self.phase = Phase::Authenticating(established, server, interrupted);
    Ok(turn)
  }

  /// An authentication for one command ended with the client established: the session goes on as
  /// the principal it proved, and the command runs again at the next call.
  fn authenticated(
    &mut self,
    mut established: Box<Established>,
    server: &handshake::Server,
    interrupted: Box<Interrupted>,
  ) -> Result<(), Refused> {
    established.session = server.session().cloned().ok_or(Refused::OutOfTurn)?;
    established.policy_read_rules = None;
    established.policy_commit_rules = None;
    self.phase = Phase::Resuming(established, interrupted);
    Ok(())
  }

  /// The client's next command, answered.
  fn command<'a, R>(
    &mut self,
    mut established: Box<Established>,
    sources: &Sources<'_, R>,
    input: &'a [u8],
    out: &mut Vec<u8>,
  ) -> Result<Turn<'a>, Refused>
  where
    R: reads::Repository + ?Sized,
  {
    let (value, consumed) = match self.parse(input)? {
      Parsed::NeedMore { needed } => {
        self.phase = Phase::Commands(established);
        return Ok(Turn::NeedMore { needed });
      }
      Parsed::Item { value, consumed } => (value, consumed),
    };
    if established.current_access(&sources.policy) < authz::Access::Read {
      return self.command_without_read(established, sources, &value, input, consumed, out);
    }
    let authentication = established.reads_authentication(&sources.policy);
    let session = established.reads_session(&sources.policy, authentication);
    let outcome = read_answer(sources, &session, &value, out).map_err(Refused::Item)?;
    match outcome {
      Outcome::Answered => {
        self.phase = Phase::Commands(established);
        Ok(Turn::Took { consumed })
      }
      Outcome::Authenticate => {
        let item = input.get(..consumed).ok_or(Refused::Malformed)?;
        self.ask_for_read(established, item.to_vec(), &sources.policy, out)?;
        Ok(Turn::Took { consumed })
      }
      Outcome::Streaming(stream) => {
        self.phase = Phase::Streaming(established, Box::new(stream));
        Ok(Turn::Took { consumed })
      }
      Outcome::Close => Err(Refused::Malformed),
      Outcome::Elsewhere => {
        let (name, params) = command_of(&value).ok_or(Refused::Malformed)?;
        let item = input.get(..consumed).ok_or(Refused::Malformed)?;
        self.dispatch_elsewhere(established, sources, (name, params, item), consumed, out)
      }
    }
  }

  /// Handles a command while the session's current principal has `Access::None` under `policy`:
  /// every read, report, replay, and lock-read command is refused `SVN_ERR_RA_NOT_AUTHORIZED` (or
  /// challenges an anonymous session when authentication could grant read), while write commands
  /// still reach their own write-access checks and unknown commands answer `UnknownCommand`.
  fn command_without_read<'a, R>(
    &mut self,
    established: Box<Established>,
    sources: &Sources<'_, R>,
    value: &Value<'a>,
    input: &'a [u8],
    consumed: usize,
    out: &mut Vec<u8>,
  ) -> Result<Turn<'a>, Refused>
  where
    R: reads::Repository + ?Sized,
  {
    let (name, params) = command_of(value).ok_or(Refused::Malformed)?;
    let item = input.get(..consumed).ok_or(Refused::Malformed)?;
    if let Some(interrupted) = read_interrupted(name, item) {
      self.ask_or_deny_read(established, interrupted, &sources.policy, out)?;
      return Ok(Turn::Took { consumed });
    }
    if is_write_or_session_command(name) {
      return self.dispatch_elsewhere(established, sources, (name, params, item), consumed, out);
    }
    ReportFailure::UnknownCommand {
      name: name.to_owned(),
    }
    .write(out)
    .map_err(Refused::Report)?;
    self.phase = Phase::Commands(established);
    Ok(Turn::Unserved {
      command: name,
      consumed,
    })
  }

  /// Dispatches a command handled outside `reads::answer` and updates the connection phase.
  fn dispatch_elsewhere<'a, R>(
    &mut self,
    mut established: Box<Established>,
    sources: &Sources<'_, R>,
    (name, params, item): (&'a str, &[Value<'a>], &[u8]),
    consumed: usize,
    out: &mut Vec<u8>,
  ) -> Result<Turn<'a>, Refused>
  where
    R: reads::Repository + ?Sized,
  {
    let answered = self.elsewhere(&mut established, sources, name, params, item, out)?;
    Ok(match answered {
      Answered::Here => {
        self.phase = Phase::Commands(established);
        Turn::Took { consumed }
      }
      Answered::Reporting(exchange) => {
        self.phase = Phase::Reporting(established, exchange);
        Turn::Took { consumed }
      }
      Answered::Authenticating(server, interrupted) => {
        self.phase = Phase::Authenticating(established, server, interrupted);
        Turn::Took { consumed }
      }
      Answered::CommitAsked => {
        self.phase = Phase::CommitAsked(established, item.to_vec());
        Turn::CommitAsked { consumed }
      }
      Answered::LockAsked => {
        self.phase = Phase::LockAsked(established, item.to_vec(), false);
        Turn::LockAsked { consumed }
      }
      Answered::Replaying(replaying) => {
        self.phase = Phase::Replaying(established, replaying);
        Turn::Took { consumed }
      }
      Answered::RevisionProperty(pending) => {
        let call = Box::new(pending.call());
        self.phase = Phase::RevisionProperty(established, pending);
        Turn::RevisionPropertyHook { call, consumed }
      }
      Answered::Unserved => {
        self.phase = Phase::Commands(established);
        Turn::Unserved {
          command: name,
          consumed,
        }
      }
    })
  }

  /// A command the read commands hand over, whose item is `item`: `reparent`, `commit`, a report
  /// command, or one not served yet.
  fn elsewhere<R>(
    &self,
    established: &mut Established,
    sources: &Sources<'_, R>,
    name: &str,
    params: &[Value<'_>],
    item: &[u8],
    out: &mut Vec<u8>,
  ) -> Result<Answered, Refused>
  where
    R: reads::Repository + ?Sized,
  {
    if name == REPARENT {
      reparent(established, params, out)?;
      return Ok(Answered::Here);
    }
    if name == COMMIT {
      return Ok(Answered::CommitAsked);
    }
    if locks::is_lock_verb(name) {
      return Ok(Answered::LockAsked);
    }
    if replays::is_replay(name) {
      return Ok(Answered::Replaying(Box::new(
        self.begin_replay(name, params, out)?,
      )));
    }
    if revprops::is_revision_property_change(name) {
      let changed =
        self.change_revision_property(established, sources, (name, params, item), false, out)?;
      return Ok(match changed {
        revprops::Changed::Answered => Answered::Here,
        revprops::Changed::Hooking(pending) => Answered::RevisionProperty(pending),
        revprops::Changed::Authenticating(server, interrupted) => {
          Answered::Authenticating(server, interrupted)
        }
      });
    }
    let Some(kind) = RequestKind::of(name) else {
      ReportFailure::UnknownCommand {
        name: name.to_owned(),
      }
      .write(out)
      .map_err(Refused::Report)?;
      return Ok(Answered::Unserved);
    };
    let request = Request::read(kind, params).map_err(Refused::Report)?;
    let target = join_fspath(&established.base, &request.target);
    let readable = authz::may_read(established.compiled_read_rules(&sources.policy), &target);
    if kind == RequestKind::Update
      && !readable
      && let Some(server) = self.ask(established, &sources.policy, authz::Access::Read, out)?
    {
      let interrupted = Interrupted::Report {
        kind,
        command: item.to_vec(),
      };
      return Ok(Answered::Authenticating(server, Box::new(interrupted)));
    }
    Ok(
      match self.begin_report(established, sources.index, request, readable, false, out)? {
        Some(exchange) => Answered::Reporting(exchange),
        None => Answered::Here,
      },
    )
  }

  /// An authentication for one command needing `level`, as `must_have_access` asks for it
  /// (`serve.c` 832-836): where the session is anonymous and the client could authenticate to
  /// `level`, its request appended to `out`; otherwise none, nothing written.
  fn ask(
    &self,
    established: &Established,
    policy: &Policy<'_>,
    level: authz::Access,
    out: &mut Vec<u8>,
  ) -> Result<Option<Box<handshake::Server>>, Refused> {
    let Some(mechanisms) = established.mechanisms_for(policy, level) else {
      return Ok(None);
    };
    let server = handshake::Server::for_command(
      established.session.clone(),
      &mechanisms,
      self.limits.item_bytes,
      out,
    )
    .map_err(Refused::Handshake)?;
    Ok(Some(Box::new(server)))
  }

  /// A read the anonymous session may not make where the client could authenticate
  /// (`must_have_access` 829-834): the request for an authentication for it, the read kept to run
  /// again once the client is established. Where no way in is offered after all, the read is
  /// refused as one no authentication can help, "Authorization failed" (170001) with nothing
  /// before it.
  fn ask_for_read(
    &mut self,
    established: Box<Established>,
    command: Vec<u8>,
    policy: &Policy<'_>,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused> {
    self.ask_or_deny_read(established, Interrupted::Read { command }, policy, out)
  }

  /// Challenges an anonymous session for `Access::Read` to resume `interrupted`, or refuses
  /// `SVN_ERR_RA_NOT_AUTHORIZED` when authentication cannot grant read access.
  fn ask_or_deny_read(
    &mut self,
    established: Box<Established>,
    interrupted: Interrupted,
    policy: &Policy<'_>,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused> {
    match self.ask(&established, policy, authz::Access::Read, out)? {
      Some(server) => {
        self.phase = Phase::Authenticating(established, server, Box::new(interrupted));
      }
      None => {
        ReportFailure::NotAuthorized
          .write(out)
          .map_err(Refused::Report)?;
        self.phase = Phase::Commands(established);
      }
    }
    Ok(())
  }

  /// A read an authentication interrupted, run again with the principal the client proved and no
  /// trivial auth request before its answer (`must_have_access` after its `auth_request`): between
  /// commands after it, or streaming its answer.
  fn read_again<R>(
    &mut self,
    mut established: Box<Established>,
    command: &[u8],
    sources: &Sources<'_, R>,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused>
  where
    R: reads::Repository + ?Sized,
  {
    if established.current_access(&sources.policy) < authz::Access::Read {
      ReportFailure::NotAuthorized
        .write(out)
        .map_err(Refused::Report)?;
      self.phase = Phase::Commands(established);
      return Ok(());
    }
    let value = self.whole_item(command)?;
    let session = established.reads_session(&sources.policy, reads::Authentication::Done);
    let outcome = read_answer(sources, &session, &value, out).map_err(Refused::Item)?;
    self.phase = match outcome {
      Outcome::Answered => Phase::Commands(established),
      Outcome::Streaming(stream) => Phase::Streaming(established, Box::new(stream)),
      // The read answered `Authenticate` once and is read whole again: with `Done` it asks for
      // nothing and is the same read, so none of these comes back; were one to, the connection
      // ends rather than leave the command unanswered.
      Outcome::Close | Outcome::Elsewhere | Outcome::Authenticate => {
        return Err(Refused::Malformed);
      }
    };
    Ok(())
  }

  /// A report command's exchange begun (`Reporter::begin`): its exchange, or `None` where it was
  /// refused at once, its refusal written.
  fn begin_report(
    &self,
    established: &Established,
    index: &Index,
    request: Request,
    readable: bool,
    authenticated_now: bool,
    out: &mut Vec<u8>,
  ) -> Result<Option<Box<Exchange>>, Refused> {
    let context = Context {
      session: &established.session,
      session_path: &established.base,
      youngest: index.youngest(),
      readable,
      authenticated_now,
      room: self.limits.report_room,
      item_bytes: self.limits.item_bytes,
      most_open: self.limits.most_open,
    };
    Ok(
      match Exchange::begin(&context, request, out).map_err(Refused::Report)? {
        Opened::Reporting(mut exchange) => {
          exchange.set_loopback(self.is_loopback);
          exchange.set_copy_step(self.copy_step);
          Some(exchange)
        }
        Opened::Failed(_) => None,
      },
    )
  }

  /// The command an authentication for it interrupted, run again with the principal the client
  /// proved and no trivial auth request before its answer.
  fn resume<'a, R>(
    &mut self,
    mut established: Box<Established>,
    interrupted: Interrupted,
    sources: &Sources<'_, R>,
    out: &mut Vec<u8>,
  ) -> Result<Turn<'a>, Refused>
  where
    R: reads::Repository + ?Sized,
  {
    match interrupted {
      Interrupted::Read { command } => self.read_again(established, &command, sources, out)?,
      Interrupted::Lock { command } => {
        self.phase = Phase::LockAsked(established, command, true);
        return Ok(Turn::LockAsked { consumed: 0 });
      }
      Interrupted::RevisionProperty { command } => {
        let value = self.whole_item(&command)?;
        let (name, params) = command_of(&value).ok_or(Refused::Malformed)?;
        let asked = (name, params, command.as_slice());
        match self.change_revision_property(&mut established, sources, asked, true, out)? {
          revprops::Changed::Hooking(pending) => {
            let call = Box::new(pending.call());
            self.phase = Phase::RevisionProperty(established, pending);
            return Ok(Turn::RevisionPropertyHook { call, consumed: 0 });
          }
          revprops::Changed::Answered | revprops::Changed::Authenticating(..) => {
            self.phase = Phase::Commands(established);
          }
        }
      }
      Interrupted::Commit { command, begin } => {
        self.begin_commit(established, command, begin, true, &sources.policy, out)?;
      }
      Interrupted::Report { kind, command } => {
        self.resume_report(established, kind, &command, sources, out)?;
      }
      Interrupted::Replay { command } => {
        self.resume_replay(established, &command, sources, out)?;
      }
    }
    Ok(Turn::Wrote)
  }

  /// Resumes a report command (`update`, `status`, `switch`, `diff`) after authentication.
  fn resume_report<R>(
    &mut self,
    mut established: Box<Established>,
    kind: RequestKind,
    command: &[u8],
    sources: &Sources<'_, R>,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused>
  where
    R: reads::Repository + ?Sized,
  {
    let request = {
      let value = self.whole_item(command)?;
      let (_, params) = command_of(&value).ok_or(Refused::Malformed)?;
      Request::read(kind, params).map_err(Refused::Report)?
    };
    let target = join_fspath(&established.base, &request.target);
    let readable = established.current_access(&sources.policy) >= authz::Access::Read
      && authz::may_read(established.compiled_read_rules(&sources.policy), &target);
    let begun = self.begin_report(&established, sources.index, request, readable, true, out)?;
    self.phase = match begun {
      Some(exchange) => Phase::Reporting(established, exchange),
      None => Phase::Commands(established),
    };
    Ok(())
  }

  /// Resumes a `replay` or `replay-range` command after authentication without emitting a second
  /// trivial authentication request.
  fn resume_replay<R>(
    &mut self,
    established: Box<Established>,
    command: &[u8],
    sources: &Sources<'_, R>,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused>
  where
    R: reads::Repository + ?Sized,
  {
    if established.current_access(&sources.policy) < authz::Access::Read {
      ReportFailure::NotAuthorized
        .write(out)
        .map_err(Refused::Report)?;
      self.phase = Phase::Commands(established);
      return Ok(());
    }
    let value = self.whole_item(command)?;
    let (name, params) = command_of(&value).ok_or(Refused::Malformed)?;
    let mut discard = Vec::new();
    let replaying = self.begin_replay(name, params, &mut discard)?;
    self.phase = Phase::Replaying(established, Box::new(replaying));
    Ok(())
  }

  /// A commit begun through A-655's entry point, `authenticated_now` once the client has just
  /// authenticated for it.
  fn begin_commit(
    &mut self,
    established: Box<Established>,
    command: Vec<u8>,
    begin: CommitBegin,
    authenticated_now: bool,
    policy: &Policy<'_>,
    out: &mut Vec<u8>,
  ) -> Result<(), Refused> {
    let begun = self.call_commit(
      &established,
      &command,
      &begin,
      authenticated_now,
      policy,
      out,
    )?;
    match begun {
      Begun::Driving(drive) => self.phase = Phase::Committing(established, drive),
      Begun::Answered => self.phase = Phase::Commands(established),
      Begun::Close => return Err(Refused::Malformed),
      Begun::Authenticate => {
        let asked = if authenticated_now {
          None
        } else {
          self.ask(&established, policy, authz::Access::Write, out)?
        };
        match asked {
          Some(server) => {
            let interrupted = Box::new(Interrupted::Commit { command, begin });
            self.phase = Phase::Authenticating(established, server, interrupted);
          }
          None => {
            ReportFailure::NotAuthorized
              .write(out)
              .map_err(Refused::Report)?;
            self.phase = Phase::Commands(established);
          }
        }
      }
    }
    Ok(())
  }

  /// A-655's entry point called with the kept `commit` item and the session as it stands.
  fn call_commit(
    &self,
    established: &Established,
    command: &[u8],
    begin: &CommitBegin,
    authenticated_now: bool,
    policy: &Policy<'_>,
    out: &mut Vec<u8>,
  ) -> Result<Begun, Refused> {
    let Ok(user) = principal_name(&established.session.principal) else {
      ReportFailure::NotAuthorized
        .write(out)
        .map_err(Refused::Report)?;
      return Ok(Begun::Answered);
    };
    let value = self.whole_item(command)?;
    let (_, params) = command_of(&value).ok_or(Refused::Malformed)?;
    let kept = &established.mechanisms;
    let session = commit_drive::Session {
      base_path: &established.base,
      repository_url: &established.repository_url,
      filesystem: policy.filesystem,
      user,
      anonymous: policy.anonymous,
      authenticated: policy.authenticated,
      can_authenticate: kept.tunnel_user.is_some() || kept.cram_md5,
      authz: policy.authz,
    };
    let start = Start {
      transaction: begin.start.transaction.clone(),
      now: begin.start.now,
      room: begin.start.room,
      meta_room: begin.meta_room,
      authenticated_now,
    };
    commit_drive::commit_with_rules(
      params,
      &session,
      start,
      established.effective_commit_rules(),
      out,
    )
    .map_err(Refused::Item)
  }

  /// A commit's drive takes the client's next editor command.
  fn editing<'a, R>(
    &mut self,
    established: Box<Established>,
    mut drive: Box<Drive>,
    sources: &Sources<'_, R>,
    input: &'a [u8],
    out: &mut Vec<u8>,
  ) -> Result<Turn<'a>, Refused>
  where
    R: commit_drive::Green + ?Sized,
  {
    let (value, consumed) = match self.parse(input)? {
      Parsed::NeedMore { needed } => {
        self.phase = Phase::Committing(established, drive);
        return Ok(Turn::NeedMore { needed });
      }
      Parsed::Item { value, consumed } => (value, consumed),
    };
    let step = drive
      .command(
        sources.index,
        sources.repository,
        sources.locks,
        sources.texts,
        &value,
        out,
      )
      .map_err(Refused::Item)?;
    self.stepped(established, drive, step, consumed)
  }

  /// Where a drive's step leaves the connection, and its turn, `consumed` the bytes the step took.
  fn stepped<'a>(
    &mut self,
    established: Box<Established>,
    mut drive: Box<Drive>,
    step: Step,
    consumed: usize,
  ) -> Result<Turn<'a>, Refused> {
    if let Some(refused) = drive.take_refused() {
      self.drive_refused = Some(refused);
    }
    Ok(match step {
      Step::Taken | Step::Refused | Step::Dropped => {
        self.phase = Phase::Committing(established, drive);
        Turn::Took { consumed }
      }
      Step::Ended => {
        self.phase = Phase::Commands(established);
        Turn::Took { consumed }
      }
      Step::Hook(due) => {
        self.phase = Phase::Hooked(established, drive);
        Turn::Hook { due, consumed }
      }
      Step::Accepted(work) => {
        self.phase = Phase::Accepted(established);
        Turn::Accepted { work, consumed }
      }
      Step::Close => return Err(Refused::Malformed),
    })
  }

  /// One of the client's commands after its commit was refused at `close-edit`: `abort-edit` or
  /// `success` ends the edit, anything else is dropped unread (`editorp.c` 1193-1208).
  fn dropping<'a>(
    &mut self,
    established: Box<Established>,
    input: &'a [u8],
  ) -> Result<Turn<'a>, Refused> {
    let (value, consumed) = match self.parse(input)? {
      Parsed::NeedMore { needed } => {
        self.phase = Phase::Dropping(established);
        return Ok(Turn::NeedMore { needed });
      }
      Parsed::Item { value, consumed } => (value, consumed),
    };
    let ends = match &value {
      Value::List(parts) => {
        matches!(parts.first(), Some(Value::Word(word)) if *word == ABORT_EDIT || *word == SUCCESS)
      }
      _ => false,
    };
    self.phase = if ends {
      Phase::Commands(established)
    } else {
      Phase::Dropping(established)
    };
    Ok(Turn::Took { consumed })
  }

  /// A read's answer resumed within the room.
  fn stream<'a, R>(
    &mut self,
    mut established: Box<Established>,
    mut stream: Box<Stream>,
    sources: &Sources<'_, R>,
    out: &mut Vec<u8>,
    budget: Budget,
  ) -> Result<Turn<'a>, Refused>
  where
    R: reads::Repository + ?Sized,
  {
    let authentication = established.reads_authentication(&sources.policy);
    let session = established.reads_session(&sources.policy, authentication);
    let progress = stream
      .resume(sources.index, sources.repository, &session, out, budget)
      .map_err(Refused::Item)?;
    self.phase = match progress {
      reads::Progress::More => Phase::Streaming(established, stream),
      reads::Progress::Done => Phase::Commands(established),
      reads::Progress::Close => return Err(Refused::Aborted),
      reads::Progress::Waiting(wanted) => {
        self.phase = Phase::Streaming(established, stream);
        return Ok(Turn::Waiting(wanted));
      }
    };
    Ok(Turn::Wrote)
  }

  /// A report command's exchange, on.
  fn exchange<'a, R>(
    &mut self,
    mut established: Box<Established>,
    mut exchange: Box<Exchange>,
    sources: &Sources<'_, R>,
    input: &'a [u8],
    out: &mut Vec<u8>,
    budget: Budget,
  ) -> Result<Turn<'a>, Refused>
  where
    R: reads::Repository + ?Sized,
  {
    let drive_sources = report::drive::Sources {
      index: sources.index,
      repository: sources.repository,
      locks: sources.locks,
      now: sources.now,
      rules: established.compiled_read_rules(&sources.policy),
    };
    let turn = exchange
      .receive(&drive_sources, input, out, budget)
      .map_err(Refused::Report)?;
    Ok(match turn {
      ExchangeTurn::NeedMore { needed } => {
        self.phase = Phase::Reporting(established, exchange);
        Turn::NeedMore { needed }
      }
      ExchangeTurn::Took { consumed } => {
        self.phase = Phase::Reporting(established, exchange);
        Turn::Took { consumed }
      }
      ExchangeTurn::Wrote => {
        self.phase = Phase::Reporting(established, exchange);
        Turn::Wrote
      }
      ExchangeTurn::Waiting(wanted) => {
        self.phase = Phase::Reporting(established, exchange);
        Turn::Waiting(wanted)
      }
      ExchangeTurn::Answered { consumed } => {
        self.phase = Phase::Commands(established);
        Turn::Took { consumed }
      }
    })
  }

  /// The client's next item within the connection's bounds.
  fn parse<'a>(&self, input: &'a [u8]) -> Result<Parsed<'a>, Refused> {
    Parser::new(command_bounds(self.limits.item_bytes))
      .parse(input)
      .map_err(Refused::Item)
  }

  /// A command's item kept whole, read again within the connection's bounds.
  fn whole_item<'b>(&self, item: &'b [u8]) -> Result<Value<'b>, Refused> {
    match self.parse(item)? {
      Parsed::Item { value, .. } => Ok(value),
      Parsed::NeedMore { .. } => Err(Refused::Malformed),
    }
  }
}

/// How a command the read commands handed over was answered.
enum Answered {
  /// Here: `reparent`, or a report command refused at once.
  Here,
  /// A report command begun: its exchange runs.
  Reporting(Box<Exchange>),
  /// An authentication for the command asked: it runs, then the command again.
  Authenticating(Box<handshake::Server>, Box<Interrupted>),
  /// `commit`: the caller's start is awaited.
  CommitAsked,
  /// A lock verb: the caller's judging is awaited.
  LockAsked,
  /// A replay: its answer goes on at the next call.
  Replaying(Box<replays::Replaying>),
  /// A revision property change past its checks: its pre-hook is the caller's to run.
  RevisionProperty(Box<revprops::Pending>),
  /// As a command not served yet.
  Unserved,
}

/// `reparent`: a trivial auth request, then the session moved to the URL's path, or refused for a
/// URL outside the repository (`serve.c` `reparent`). A URL that is no string, holds a NUL or is no
/// UTF-8 ends the connection, as the report's do.
fn reparent(
  established: &mut Established,
  params: &[Value<'_>],
  out: &mut Vec<u8>,
) -> Result<(), Refused> {
  let Some(Value::String(url)) = params.first() else {
    return Err(Refused::Malformed);
  };
  if url.contains(&0) {
    return Err(Refused::Malformed);
  }
  let url = std::str::from_utf8(url).map_err(|_| Refused::Malformed)?;
  write_trivial_auth(out).map_err(Refused::Report)?;
  match repository_path(&established.session.root_url, url) {
    Ok(base) => {
      established.base = base;
      write_empty_success(out).map_err(Refused::Report)
    }
    Err(failure) => failure.write(out).map_err(Refused::Report),
  }
}

/// A read command's answer: `get-lock` and `get-locks` from the lock table at the call's instant (A-693 part 1),
/// every other one by [`reads::answer`].
fn read_answer<R>(
  sources: &Sources<'_, R>,
  session: &reads::Session<'_>,
  value: &Value<'_>,
  out: &mut Vec<u8>,
) -> Result<Outcome, ItemError>
where
  R: reads::Repository + ?Sized,
{
  let locks = (sources.locks, sources.now);
  reads::answer_lock_read(
    sources.index,
    sources.repository,
    locks,
    session,
    value,
    out,
  )
  .unwrap_or_else(|| reads::answer(sources.index, sources.repository, session, value, out))
}

/// A command item's name, lent from the client's bytes, and its parameters.
fn command_of<'v, 'a>(value: &'v Value<'a>) -> Option<(&'a str, &'v [Value<'a>])> {
  let Value::List(parts) = value else {
    return None;
  };
  match parts.as_slice() {
    [Value::Word(name), Value::List(params), ..] => Some((*name, params)),
    _ => None,
  }
}

/// The [`Interrupted`] read/report/replay record for `name` when a session lacks read access.
fn read_interrupted(name: &str, item: &[u8]) -> Option<Interrupted> {
  if READ_COMMANDS.contains(&name) {
    Some(Interrupted::Read {
      command: item.to_vec(),
    })
  } else if replays::is_replay(name) {
    Some(Interrupted::Replay {
      command: item.to_vec(),
    })
  } else {
    RequestKind::of(name).map(|kind| Interrupted::Report {
      kind,
      command: item.to_vec(),
    })
  }
}

/// Whether `name` is handled by write or session-control paths rather than read access.
fn is_write_or_session_command(name: &str) -> bool {
  matches!(name, COMMIT | REPARENT)
    || locks::is_lock_verb(name)
    || revprops::is_revision_property_change(name)
}

/// A repository's root URL as A-655 compares a copy source's with it, decoded as
/// `svn_path_uri_decode` decodes it (`serve.c` 1551); `None` for one that names no UTF-8 path.
fn decoded_url(root_url: &[u8]) -> Option<String> {
  let url = std::str::from_utf8(root_url).ok()?;
  String::from_utf8(uri_decode(url)).ok()
}

/// The principal's name as a commit records it in `svn:author` (`serve.c` 1536-1541): none for no
/// one; a name that is no UTF-8, which no `svn:` property may hold, is an error, and its commit is
/// refused "Authorization failed".
fn principal_name(principal: &Principal) -> Result<Option<&str>, std::str::Utf8Error> {
  match principal {
    Principal::Anonymous => Ok(None),
    Principal::User(name) => std::str::from_utf8(name).map(Some),
  }
}

/// Appends a command failure of `errors`, outermost first, each with no source file and line, as a
/// release build of `svnserve` writes them (`marshal.c` `svn_ra_svn__write_cmd_failure`).
fn write_failure(errors: &[(u32, String)], out: &mut Vec<u8>) -> Result<(), Refused> {
  let errors = errors
    .iter()
    .map(|(code, message)| {
      Value::List(vec![
        Value::Number(u64::from(*code)),
        Value::String(message.as_bytes()),
        Value::String(b""),
        Value::Number(0),
      ])
    })
    .collect();
  ra_svn::write(
    &Value::List(vec![Value::Word(FAILURE), Value::List(errors)]),
    out,
  )
  .map_err(Refused::Item)
}

#[cfg(test)]
mod redteam_tests {
  use super::*;
  use crate::report::drive::green::{Green, NOW, repository};
  use crate::report::recorded::{ROOT_URL, UUID};

  /// Shape: bounds large enough for every test command.
  const LIMITS: Limits = Limits {
    item_bytes: 1 << 20,
    report_room: 1 << 20,
    most_open: 64,
  };
  /// Shape: a budget large enough for every test command.
  const BUDGET: Budget = Budget {
    room: 1 << 20,
    steps: 1 << 16,
    quantum: None,
  };
  /// Shape: a client answer naming `ROOT_URL` with `edit-pipeline`.
  const OPEN_ROOT: &[u8] =
    b"( 2 ( edit-pipeline svndiff1 absent-entries depth mergeinfo log-revprops ) 20:svn://127.0.0.1/repo 8:SVN/1.15 ( ) ) ";
  /// Shape: the client's `EXTERNAL` auth-response.
  const EXTERNAL_AUTH: &[u8] = b"( EXTERNAL ( 0: ) ) ";
  /// Format: `SVN_ERR_RA_NOT_AUTHORIZED` "Authorization failed".
  const NOT_AUTHORIZED: &str = "( failure ( ( 170001 20:Authorization failed 0: 0 ) ) ) ";

  /// Establishes an authenticated session as `user` via `EXTERNAL` on the fixtures repository.
  fn authenticated_session(user: &[u8]) -> Connection {
    let mut out = Vec::new();
    let mut connection = Connection::new(LIMITS, &mut out).unwrap();
    let Turn::Opened { consumed, .. } = connection
      .receive(None::<&Sources<'_, Green>>, OPEN_ROOT, &mut out, BUDGET)
      .unwrap()
    else {
      panic!("expected Opened");
    };
    assert_eq!(consumed, OPEN_ROOT.len());
    let repository = Repository {
      uuid: UUID,
      root_url: ROOT_URL,
      realm: UUID,
      mergeinfo: true,
      anonymous: false,
      tunnel_user: Some(user),
      cram_md5: true,
    };
    assert_eq!(connection.open(&repository, &mut out), Ok(Access::Asked));
    let Turn::Established { .. } = connection
      .receive(None::<&Sources<'_, Green>>, EXTERNAL_AUTH, &mut out, BUDGET)
      .unwrap()
    else {
      panic!("expected Established");
    };
    connection
  }

  /// Sends one command on `connection` under `sources` until it awaits the next command.
  fn send_command(
    connection: &mut Connection,
    sources: &Sources<'_, Green>,
    command: &[u8],
  ) -> String {
    let mut out = Vec::new();
    let mut rest = command;
    loop {
      match connection.receive(Some(sources), rest, &mut out, BUDGET) {
        Ok(Turn::Took { consumed } | Turn::Established { consumed, .. }) => {
          rest = &rest[consumed..];
        }
        Ok(Turn::Wrote) => {}
        Ok(Turn::NeedMore { .. }) => return String::from_utf8_lossy(&out).into_owned(),
        other => panic!(
          "unexpected turn for {:?}: {other:?}",
          String::from_utf8_lossy(command)
        ),
      }
    }
  }

  /// SVN-1: Do authenticate a user and run every read/report/replay/lock-read command while
  /// `policy.authenticated == Access::None` and `policy.authz == None`, then repeat as a user
  /// with `Access::Write`. Expect: every single read command refused `E170001`
  /// ("Authorization failed") with zero repository data leaked when `Access::None`, while
  /// `Access::Write` succeeds.
  #[test]
  fn authenticated_user_with_none_access_is_refused_every_read_command() {
    let (index, green) = repository();
    let locks = LockTable::new();
    let texts = crate::commit::drive::HeldTexts::new();
    let denied = Sources {
      index: &index,
      repository: &green,
      locks: &locks,
      now: NOW,
      policy: Policy {
        anonymous: authz::Access::None,
        authenticated: authz::Access::None,
        authz: None,
        filesystem: "repo",
      },
      texts: &texts,
    };
    let allowed = Sources {
      policy: Policy {
        anonymous: authz::Access::None,
        authenticated: authz::Access::Write,
        authz: None,
        filesystem: "repo",
      },
      ..denied
    };
    let commands: [&[u8]; 16] = [
      b"( get-latest-rev ( ) ) ",
      b"( get-dated-rev ( 27:2026-11-19T00:00:00.000000Z ) ) ",
      b"( rev-proplist ( 1 ) ) ",
      b"( rev-prop ( 1 7:svn:log ) ) ",
      b"( check-path ( 5:trunk ( 1 ) ) ) ",
      b"( stat ( 5:trunk ( 1 ) ) ) ",
      b"( get-dir ( 5:trunk ( 1 ) true true ( kind ) ) ) ",
      b"( get-file ( 11:trunk/a.txt ( 1 ) true true ) ) ",
      b"( log ( ( 0: ) ( 1 ) ( 1 ) true false 0 false all-revprops ( ) ) ) ",
      b"( get-locations ( 11:trunk/a.txt 1 ( 1 ) ) ) ",
      b"( get-file-revs ( 11:trunk/a.txt ( 0 ) ( 1 ) false ) ) ",
      b"( get-lock ( 11:trunk/a.txt ) ) ",
      b"( get-locks ( 0: ( ) ) ) ",
      b"( update ( ( 1 ) 0: true infinity false false ) ) ",
      b"( status ( ( 1 ) 0: true infinity ) ) ",
      b"( replay ( 1 0 true ) ) ",
    ];
    let mut connection = authenticated_session(b"stranger");
    for command in commands {
      let reply = send_command(&mut connection, &denied, command);
      assert_eq!(
        reply,
        NOT_AUTHORIZED,
        "command {} must be refused E170001 when policy.authenticated == Access::None",
        String::from_utf8_lossy(command)
      );
    }
    let mut owner = authenticated_session(b"owner");
    let latest = send_command(&mut owner, &allowed, b"( get-latest-rev ( ) ) ");
    assert!(latest.contains("( success ( 6 ) ) "), "{latest}");
  }

  /// Helper that drives `Connection` through greeting + `open` + `CRAM-MD5` challenge and
  /// returns `(connection, response_wire_bytes, challenge)`.
  fn cram_handshake_until_key(wire_user: &[u8], secret: &[u8]) -> (Connection, Vec<u8>) {
    let mut out = Vec::new();
    let mut connection = Connection::new(LIMITS, &mut out).unwrap();
    let Turn::Opened { .. } = connection
      .receive(None::<&Sources<'_, Green>>, OPEN_ROOT, &mut out, BUDGET)
      .unwrap()
    else {
      panic!("expected Opened");
    };
    let repository = Repository {
      uuid: UUID,
      root_url: ROOT_URL,
      realm: UUID,
      mergeinfo: true,
      anonymous: false,
      tunnel_user: None,
      cram_md5: true,
    };
    assert_eq!(connection.open(&repository, &mut out), Ok(Access::Asked));
    out.clear();
    let choose = b"( CRAM-MD5 ( ) ) ";
    let Turn::ChallengeNeeded { .. } = connection
      .receive(None::<&Sources<'_, Green>>, choose, &mut out, BUDGET)
      .unwrap()
    else {
      panic!("expected ChallengeNeeded");
    };
    out.clear();
    let host = c"localhost";
    connection.challenge(7, 42, host, &mut out).unwrap();
    let challenge = b"<7.42@localhost>";
    let digest = CramKey::from_secret(secret).digest(challenge);
    let mut hex = String::new();
    for byte in digest {
      use std::fmt::Write as _;
      let _ = write!(&mut hex, "{byte:02x}");
    }
    let mut response = wire_user.to_vec();
    response.push(b' ');
    response.extend_from_slice(hex.as_bytes());
    let wire = format!(
      "{}:{} ",
      response.len(),
      String::from_utf8(response).unwrap()
    )
    .into_bytes();
    out.clear();
    let Turn::KeyNeeded { user, .. } = connection
      .receive(None::<&Sources<'_, Green>>, &wire, &mut out, BUDGET)
      .unwrap()
    else {
      panic!("expected KeyNeeded");
    };
    assert_eq!(user, wire_user);
    (connection, out)
  }

  fn assert_cram_wrong_password_hides_authz(key: &CramKey) {
    let (mut wrong, mut out) = cram_handshake_until_key(b"tok-stranger", b"wrong-secret");
    let verdict = wrong
      .key_as(
        Some(CramAccount {
          key,
          principal: Some(b"uid:4242"),
          authorized: false,
        }),
        &mut out,
      )
      .unwrap();
    assert_eq!(
      verdict,
      CramVerdict::Failed(handshake::AuthFailure::WrongPassword)
    );
    let wire = String::from_utf8_lossy(&out);
    assert!(wire.contains("Password incorrect"), "{wire}");
    assert!(
      !wire.contains("170001"),
      "wrong password must not leak authz: {wire}"
    );
  }

  fn assert_cram_unauthorized_denies_with_e170001(key: &CramKey) {
    let (mut denied, mut out) = cram_handshake_until_key(b"tok-stranger", b"correct-secret");
    let verdict = denied
      .key_as(
        Some(CramAccount {
          key,
          principal: Some(b"uid:4242"),
          authorized: false,
        }),
        &mut out,
      )
      .unwrap();
    assert_eq!(
      verdict,
      CramVerdict::Denied(Principal::User(b"uid:4242".to_vec()))
    );
    assert_eq!(denied.waiting(), Waiting::Ended);
    let wire = String::from_utf8_lossy(&out);
    assert_eq!(
      wire,
      "( success ( ) ) ( failure ( ( 170001 36:No access allowed to this repository 0: 0 ) ) ) "
    );
  }

  fn assert_cram_authorized_binds_canonical_principal(key: &CramKey) -> Connection {
    let (mut authed, mut out) = cram_handshake_until_key(b"deadbeef01", b"correct-secret");
    let verdict = authed
      .key_as(
        Some(CramAccount {
          key,
          principal: Some(b"uid:1000"),
          authorized: true,
        }),
        &mut out,
      )
      .unwrap();
    assert_eq!(
      verdict,
      CramVerdict::Established(Principal::User(b"uid:1000".to_vec()))
    );
    assert_eq!(
      authed.session().map(|session| &session.principal),
      Some(&Principal::User(b"uid:1000".to_vec()))
    );
    authed
  }

  fn assert_unrecovered_store_emits_typed_e160004(authed: &mut Connection) {
    let (code, message) = Unserved::StoreUnrecovered { name: b"repo" }.failure();
    assert_eq!(code, 160_004);
    assert!(
      String::from_utf8_lossy(&message).contains("unrecovered"),
      "{}",
      String::from_utf8_lossy(&message)
    );
    let mut out = Vec::new();
    authed
      .fail_command(
        160_004,
        "Repository 'repo' store is unrecovered or corrupt",
        &mut out,
      )
      .unwrap();
    assert_eq!(authed.waiting(), Waiting::Ended);
    let wire = String::from_utf8_lossy(&out);
    assert!(
      wire.contains("160004") && wire.contains("unrecovered"),
      "{wire}"
    );
  }

  /// SVN-1 + SVN-2 + Bonus: Do CRAM-MD5 `key_as` with (a) wrong password on an unauthorized user,
  /// (b) valid password on an unauthorized user, (c) valid password on an authorized token whose
  /// canonical principal differs from the wire token id, and (d) `Unserved::StoreUnrecovered` +
  /// `Connection::fail_command`. Expect: (a) `WrongPassword` with no authorization oracle,
  /// (b) `Denied` with `( success ( ) )` followed by `E170001 "No access allowed to this
  /// repository"`, (c) `Established(Principal::User(b"uid:1000"))`, and (d) typed `E160004` frames.
  #[test]
  fn cram_key_as_enforces_authz_binds_canonical_principal_and_unrecovered_store_fails_typed() {
    let key = CramKey::from_secret(b"correct-secret");
    assert_cram_wrong_password_hides_authz(&key);
    assert_cram_unauthorized_denies_with_e170001(&key);
    let mut authed = assert_cram_authorized_binds_canonical_principal(&key);
    assert_unrecovered_store_emits_typed_e160004(&mut authed);
  }

  /// Opens an anonymous session whose repository also offers `EXTERNAL` for `tunnel_user`.
  fn anonymous_session_with_external(user: &[u8]) -> Connection {
    let mut out = Vec::new();
    let mut connection = Connection::new(LIMITS, &mut out).unwrap();
    let Turn::Opened { .. } = connection
      .receive(None::<&Sources<'_, Green>>, OPEN_ROOT, &mut out, BUDGET)
      .unwrap()
    else {
      panic!("expected Opened");
    };
    let repository = Repository {
      uuid: UUID,
      root_url: ROOT_URL,
      realm: UUID,
      mergeinfo: true,
      anonymous: true,
      tunnel_user: Some(user),
      cram_md5: false,
    };
    assert_eq!(connection.open(&repository, &mut out), Ok(Access::Asked));
    let Turn::Established { .. } = connection
      .receive(
        None::<&Sources<'_, Green>>,
        b"( ANONYMOUS ( 0: ) ) ",
        &mut out,
        BUDGET,
      )
      .unwrap()
    else {
      panic!("expected anonymous Established");
    };
    connection
  }

  /// Do send `status`, `switch`, `diff`, `replay`, and `replay-range` on an anonymous session
  /// when `policy.anonymous == Access::None` and `policy.authenticated == Access::Read`, then
  /// satisfy the challenge via `EXTERNAL`. Expect: each command emits an authentication challenge
  /// naming `EXTERNAL` (rather than failing immediately) and resumes cleanly once authenticated.
  #[test]
  fn anonymous_report_and_replay_commands_challenge_and_resume_when_auth_grants_read() {
    let (index, green) = repository();
    let locks = LockTable::new();
    let texts = crate::commit::drive::HeldTexts::new();
    let sources = Sources {
      index: &index,
      repository: &green,
      locks: &locks,
      now: NOW,
      policy: Policy {
        anonymous: authz::Access::None,
        authenticated: authz::Access::Read,
        authz: None,
        filesystem: "repo",
      },
      texts: &texts,
    };

    let cases: &[(&str, &[u8], bool)] = &[
      ("status", b"( status ( 0: true ( 0 ) infinity ) ) ", true),
      (
        "switch",
        b"( switch ( ( 0 ) 0: true 20:svn://127.0.0.1/repo infinity ) ) ",
        true,
      ),
      (
        "diff",
        b"( diff ( ( 0 ) 0: true false 20:svn://127.0.0.1/repo false infinity ) ) ",
        true,
      ),
      ("replay", b"( replay ( 0 0 true ) ) ", false),
      ("replay-range", b"( replay-range ( 0 0 0 true ) ) ", false),
    ];

    for (label, command, is_report) in cases {
      let mut conn = anonymous_session_with_external(b"alice");
      let challenge = send_command(&mut conn, &sources, command);
      assert!(
        challenge.contains("EXTERNAL"),
        "{label}: expected auth challenge, got {challenge}"
      );
      assert!(
        !challenge.contains("170001"),
        "{label}: must challenge before denying, got {challenge}"
      );
      let after_auth = send_command(&mut conn, &sources, EXTERNAL_AUTH);
      assert!(
        !after_auth.contains("170001"),
        "{label}: resumed command must be authorized, got {after_auth}"
      );
      if *is_report {
        let report_end = send_command(
          &mut conn,
          &sources,
          b"( set-path ( 0: 0 false ( ) infinity ) ) ( finish-report ( ) ) ",
        );
        assert!(
          report_end.contains("close-edit") && !report_end.contains("170001"),
          "{label}: report must finish cleanly, got {report_end}"
        );
      } else {
        assert!(
          after_auth.contains("finish-replay") && after_auth.contains("( success ( ) )"),
          "{label}: replay must finish cleanly without duplicate trivial auth, got {after_auth}"
        );
        assert!(
          !after_auth.contains("( success ( ( ) 0: ) )"),
          "{label}: resumed replay must not emit a redundant trivial auth request: {after_auth}"
        );
      }
    }
  }

  /// Round-4 Blocker 2 (`Connection::set_read_rules` unit check): Do install compiled policy read
  /// rules via `Connection::set_read_rules` denying the first child directory under `/` while
  /// keeping `Policy::authz == None`, and send `get-dir` on the denied child and on `/`. Expect:
  /// `get-dir` on the denied child fails with `E170001` and `get-dir` on `/` omits the denied child.
  #[test]
  fn set_read_rules_enforces_per_path_deny_read_without_authz_file() {
    let (index, green) = repository();
    let youngest = index.youngest();
    let entries = index.listing("/", youngest).unwrap().unwrap();
    let (hidden, _) = entries.first().expect("fixture has root child");
    let locks = LockTable::new();
    let texts = crate::commit::drive::HeldTexts::new();
    let sources = Sources {
      index: &index,
      repository: &green,
      locks: &locks,
      now: NOW,
      policy: Policy {
        anonymous: authz::Access::None,
        authenticated: authz::Access::Write,
        authz: None,
        filesystem: "repo",
      },
      texts: &texts,
    };
    let rules = authz::PrincipalRules::from_read_rules(
      false,
      &[
        authz::ReadPathRule {
          segments: vec![],
          allow: true,
        },
        authz::ReadPathRule {
          segments: vec![authz::PolicySegment::Literal(hidden.as_bytes().into())],
          allow: false,
        },
      ],
    );
    let mut conn = authenticated_session(b"alice");
    conn.set_read_rules(Some(rules));
    let cmd_hidden = format!(
      "( get-dir ( {}:{} ( {youngest} ) false true ( kind ) false ) ) ",
      hidden.len(),
      hidden
    );
    let hidden_out = send_command(&mut conn, &sources, cmd_hidden.as_bytes());
    assert!(
      hidden_out.contains("170001"),
      "denied path must fail E170001: {hidden_out}"
    );
    let cmd_root = format!("( get-dir ( 0: ( {youngest} ) false true ( kind ) false ) ) ");
    let root_out = send_command(&mut conn, &sources, cmd_root.as_bytes());
    let hidden_token = format!("{}:{}", hidden.len(), hidden);
    assert!(
      !root_out.contains(&hidden_token),
      "root listing must hide denied entry {hidden}: {root_out}"
    );
  }

  /// Drives a `Connection` through `commit`, hooks, and editor commands, returning the raw wire
  /// output.
  fn drive_commit_wire<R: reads::Repository + commit_drive::Green + ?Sized>(
    conn: &mut Connection,
    sources: &Sources<'_, R>,
    input: &[u8],
  ) -> String {
    let mut out = Vec::new();
    let mut rest = input;
    loop {
      match conn.receive(Some(sources), rest, &mut out, BUDGET).unwrap() {
        Turn::Took { consumed } | Turn::Established { consumed, .. } => rest = &rest[consumed..],
        Turn::CommitAsked { consumed } => {
          rest = &rest[consumed..];
          conn
            .commit(
              CommitStart {
                transaction: "1-1".to_owned(),
                now: NOW,
                room: BUDGET.room,
              },
              sources,
              &mut out,
            )
            .unwrap();
        }
        Turn::Hook { consumed, .. } => {
          rest = &rest[consumed..];
          let _ = conn.answer_hook(Ok(()), sources, &mut out).unwrap();
        }
        Turn::Wrote => {}
        Turn::NeedMore { .. } => return String::from_utf8_lossy(&out).into_owned(),
        other => panic!("unexpected turn: {other:?}"),
      }
    }
  }

  /// Round-11 Item 3 (`R10-B3`, mid-edit commit-drive authz on `ra_svn`): Do install policy rules
  /// denying read on the fixture's first root child (both via `set_read_rules` alone and via
  /// `set_commit_rules` with `CommitRules::Policy` granting `Allow Submit /` without `Read` on the
  /// denied subtree), then send `commit` + `open-root` + `open-dir` + `open-file` +
  /// `apply-textdelta` + `close-file` targeting a file inside the denied subtree. Expect: refused
  /// immediately with `E220001` (`Unreadable`), leaking zero `actual:` MD5 checksum bytes.
  #[test]
  fn round11_item3_ra_svn_commit_drive_refuses_denied_read_without_checksum_leak() {
    let (index, green) = repository();
    let youngest = index.youngest();
    let (denied_root, _) = index
      .listing("/", youngest)
      .unwrap()
      .unwrap()
      .into_iter()
      .next()
      .expect("fixture has root child");
    let target_file = first_file_under(&index, &format!("/{denied_root}"), youngest)
      .expect("fixture has file under first root child");
    let rel_file = target_file.trim_start_matches('/');
    let locks = LockTable::new();
    let texts = crate::commit::drive::HeldTexts::new();
    let sources = Sources {
      index: &index,
      repository: &green,
      locks: &locks,
      now: NOW,
      policy: Policy {
        anonymous: authz::Access::None,
        authenticated: authz::Access::Write,
        authz: None,
        filesystem: "repo",
      },
      texts: &texts,
    };
    let read_rules = authz::PrincipalRules::from_read_rules(
      false,
      &[
        authz::ReadPathRule {
          segments: vec![],
          allow: true,
        },
        authz::ReadPathRule {
          segments: vec![authz::PolicySegment::Literal(denied_root.as_bytes().into())],
          allow: false,
        },
      ],
    );
    let edit_cmd = format!(
      "( commit ( 5:exfil ( ) false ( ( 7:svn:log 5:exfil ) ) ) ) \
       ( open-root ( ( {youngest} ) 2:d0 ) ) \
       ( open-file ( {}:{} 2:d0 2:c1 ( {youngest} ) ) ) \
       ( apply-textdelta ( 2:c1 ( ) ) ) \
       ( textdelta-chunk ( 2:c1 11:SVN\x00\x00\x01\x01\x02\x00\x01\x00 ) ) \
       ( textdelta-end ( 2:c1 ) ) \
       ( close-file ( 2:c1 ( 32:11111111111111111111111111111111 ) ) ) \
       ( abort-edit ( ) ) ",
      rel_file.len(),
      rel_file
    );

    // 1. Read rules alone (`set_read_rules`) guard commit drives against denied reads.
    let mut conn_read = authenticated_session(b"bob");
    conn_read.set_read_rules(Some(read_rules.clone()));
    let reply_read = drive_commit_wire(&mut conn_read, &sources, edit_cmd.as_bytes());
    assert!(
      reply_read.contains("220001") && !reply_read.contains("actual:"),
      "read-guarded commit drive must refuse E220001 without leaking MD5: {reply_read}"
    );

    // 2. Write-only-no-read (`Allow Submit /` + `Deny Read /<denied_root>`) must NOT escalate.
    let split = commit_drive::CommitRules::Policy {
      read: read_rules,
      submit: authz::PrincipalRules::from_read_rules(true, &[]),
      rewrite: authz::PrincipalRules::deny_all(),
      delete: authz::PrincipalRules::from_delete_rules(&[]),
    };
    let mut conn_split = authenticated_session(b"bob");
    conn_split.set_commit_rules(Some(split));
    let reply_split = drive_commit_wire(&mut conn_split, &sources, edit_cmd.as_bytes());
    assert!(
      reply_split.contains("220001") && !reply_split.contains("actual:"),
      "write-without-read must refuse E220001 without leaking MD5: {reply_split}"
    );
  }

  /// Finds the first file path at or beneath `dir` in `index` at `revision`.
  fn first_file_under(index: &Index, dir: &str, revision: u64) -> Option<String> {
    let mut stack = vec![dir.to_owned()];
    while let Some(current) = stack.pop() {
      let entries = index.listing(&current, revision).ok().flatten()?;
      for (name, id) in entries {
        let child = format!("{}/{name}", current.trim_end_matches('/'));
        if index.node_revision(id).ok()?.kind() == crate::index::NodeKind::File {
          return Some(child);
        }
        stack.push(child);
      }
    }
    None
  }

  /// Round-11 Item 7 (`changed_properties` & `pre_revprop_change` return `SVN_ERR_FS_CORRUPT`
  /// `160004` when `revision <= index.youngest()` lacks stored revision properties): Do wrap the
  /// fixture repository so `revision_properties` returns `None`, and call both `pre_revprop_change`
  /// and `changed_properties` for an existing revision (`<= youngest`) and a non-existent revision
  /// (`youngest + 1`). Expect: existing revision returns `160004`, future revision returns `160006`.
  #[test]
  fn round11_item7_missing_revprops_for_existing_revision_returns_fs_corrupt() {
    struct MissingRevprops;
    impl crate::mergeinfo::Contents for MissingRevprops {
      fn entries(&self, _: &str, _: crate::index::Revision) -> Option<Vec<String>> {
        None
      }
      fn mergeinfo_value(&self, _: &crate::index::ContentIdentity) -> Option<&[u8]> {
        None
      }
    }
    impl reads::Repository for MissingRevprops {
      fn text(
        &self,
        _: &crate::index::ContentIdentity,
        _: u64,
      ) -> Option<std::borrow::Cow<'_, [u8]>> {
        None
      }
      fn properties(&self, _: &crate::index::ContentIdentity) -> Option<Vec<(&[u8], &[u8])>> {
        None
      }
      fn revision_properties(&self, _: crate::index::Revision) -> Option<Vec<(&[u8], &[u8])>> {
        None
      }
    }

    let (index, _) = repository();
    let youngest = index.youngest();
    let existing = RevisionPropertyChange {
      revision: youngest,
      name: b"svn:log".to_vec(),
      value: Some(b"updated".to_vec()),
      expected: None,
    };
    let pre_err = pre_revprop_change(&index, &MissingRevprops, &existing, "alice".to_owned())
      .expect_err("missing revprops on existing revision must fail pre_revprop_change");
    assert_eq!(pre_err[0].0, 160_004);
    let chg_err = changed_properties(&index, &MissingRevprops, &existing)
      .expect_err("missing revprops on existing revision must fail changed_properties");
    assert_eq!(chg_err[0].0, 160_004);

    let future = RevisionPropertyChange {
      revision: youngest + 1,
      ..existing
    };
    let future_err = changed_properties(&index, &MissingRevprops, &future)
      .expect_err("revision past youngest must fail NO_SUCH_REVISION");
    assert_eq!(future_err[0].0, 160_006);
  }
}
