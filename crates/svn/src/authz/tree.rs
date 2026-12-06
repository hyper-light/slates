//! The rules one principal meets in one repository (A-606): `authz.c`'s `create_user_authz`, `trim_tree`,
//! `finalize_tree` and `lookup`, and `authz_info.c`'s `svn_authz__get_acl_access` and `svn_authz__get_global_rights`
//! (Subversion's `1.14.x` branch at `d434dc14`).
//!
//! The rules that apply to the principal are folded into a tree with one node per rule-path segment, literals by name
//! and the wildcard kinds beside them. A node keeps the rule placed on it (its sequence number and its access) and the
//! least and the most access of every rule at and beneath it. A path is walked level by level: each level's nodes are
//! the children of the last level's that its segment matches, a `**` node staying in reach at every level and its own
//! level too, and a level whose nodes hold no rule inherits the level above's. The rules eclipsed by a later `**` above
//! them are taken out first, as `trim_tree` takes them out, which changes no point answer and keeps the recursive ones
//! Subversion's.
//!
//! Where a level's nodes are reached by two routes (a `**` node by its parent and by its own repetition), Subversion
//! walks the node once per route, so a path with many segments under nested `**` rules costs it more each level; the
//! walk here keeps each node once a level, which changes no answer.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::glob::{self, Segment};
use super::model::{Acl, Model, Selector};
use super::{Access, GlobalRights, Principal, RepositoryPath};

/// The root's place in the tree.
/// Format: the first node made.
const ROOT: usize = 0;

/// The sequence number of the default rule at the root, which every rule of the file outranks.
/// Format: `acl->acl.sequence_number = 0` (`authz_parse.c` 196); rule sections count from one.
const DEFAULT_SEQUENCE: usize = 0;

/// Format: four 64-bit words cover every possible 8-bit byte (`256 / 64`).
pub const BYTE_SET_WORDS: usize = 4;

/// Format: `log2(64)` bits select the bit offset within one `u64` word of a 256-bit byte set.
const BYTE_WORD_SHIFT: u8 = 6;

/// Format: low six bits (`0..64`) index the bit within one `u64` word of a 256-bit byte set.
const BYTE_BIT_MASK: u8 = 63;

/// Format: bits per `u64` word in compact NFA state bitsets.
const WORD_BITS: usize = 64;

/// Format: total number of 8-bit byte values (`0..=255`).
const BYTE_SPACE: usize = 256;

/// Derived: one 2 MiB huge page (`2 * 1024 * 1024` bytes, matching `slates_mem::dax_object::DAX_RANGE_BYTES`)
/// caps live witness-search scratch memory per [`PrincipalRules::may_read_any_beneath`] call,
/// failing closed (`false`) if an adversarial policy exceeds the derived state cap (`A-947`
/// Round 19 `R18-W2`).
const WITNESS_SCRATCH_BYTES: usize = 2 * 1024 * 1024;

/// Format: lowest printable non-control ASCII byte (`0x20`, space).
const ASCII_PRINT_MIN: u8 = 0x20;
/// Format: highest printable non-control ASCII byte (`0x7E`, tilde).
const ASCII_PRINT_MAX: u8 = 0x7E;
/// Format: RFC 3629 §4 lowest UTF-8 continuation byte (`0x80`).
const UTF8_CONT_MIN: u8 = 0x80;
/// Format: RFC 3629 §4 highest UTF-8 continuation byte (`0xBF`).
const UTF8_CONT_MAX: u8 = 0xBF;
/// Format: RFC 3629 §4 lowest 2-byte UTF-8 lead byte (`0xC2`, rejecting overlong `0xC0..=0xC1`).
const UTF8_LEAD2_MIN: u8 = 0xC2;
/// Format: RFC 3629 §4 highest 2-byte UTF-8 lead byte (`0xDF`).
const UTF8_LEAD2_MAX: u8 = 0xDF;
/// Format: RFC 3629 §4 3-byte UTF-8 lead byte requiring second byte `>= 0xA0` (`0xE0`).
const UTF8_LEAD3_E0: u8 = 0xE0;
/// Format: RFC 3629 §4 lowest standard 3-byte UTF-8 lead byte (`0xE1`).
const UTF8_LEAD3_PLAIN_LOW_MIN: u8 = 0xE1;
/// Format: RFC 3629 §4 highest pre-surrogate 3-byte UTF-8 lead byte (`0xEC`).
const UTF8_LEAD3_PLAIN_LOW_MAX: u8 = 0xEC;
/// Format: RFC 3629 §4 3-byte UTF-8 lead byte rejecting UTF-16 surrogates (`0xED`).
const UTF8_LEAD3_ED: u8 = 0xED;
/// Format: RFC 3629 §4 lowest post-surrogate 3-byte UTF-8 lead byte (`0xEE`).
const UTF8_LEAD3_PLAIN_HIGH_MIN: u8 = 0xEE;
/// Format: RFC 3629 §4 highest 3-byte UTF-8 lead byte (`0xEF`).
const UTF8_LEAD3_MAX: u8 = 0xEF;
/// Format: RFC 3629 §4 4-byte UTF-8 lead byte requiring second byte `>= 0x90` (`0xF0`).
const UTF8_LEAD4_F0: u8 = 0xF0;
/// Format: RFC 3629 §4 lowest standard 4-byte UTF-8 lead byte (`0xF1`).
const UTF8_LEAD4_PLAIN_MIN: u8 = 0xF1;
/// Format: RFC 3629 §4 highest standard 4-byte UTF-8 lead byte (`0xF3`).
const UTF8_LEAD4_PLAIN_MAX: u8 = 0xF3;
/// Format: RFC 3629 §4 highest 4-byte UTF-8 lead byte (`0xF4`, capping `U+10FFFF`).
const UTF8_LEAD4_MAX: u8 = 0xF4;
/// Format: RFC 3629 §4 highest second byte after `0xF4` (`0x8F`).
const UTF8_F4_SECOND_MAX: u8 = 0x8F;
/// Format: RFC 3629 §4 lowest second byte after `0xF0` (`0x90`).
const UTF8_F0_SECOND_MIN: u8 = 0x90;
/// Format: RFC 3629 §4 highest second byte after `0xED` (`0x9F`).
const UTF8_ED_SECOND_MAX: u8 = 0x9F;
/// Format: RFC 3629 §4 lowest second byte after `0xE0` (`0xA0`).
const UTF8_E0_SECOND_MIN: u8 = 0xA0;
/// Format: APR `apr_fnmatch` wildcard bytes (`*`, `?`, `\`, `[`, `]`, `-`, `!`, `^`).
const FNM_STAR: u8 = b'*';
/// Format: APR `apr_fnmatch` single-byte wildcard (`?`).
const FNM_QUESTION: u8 = b'?';
/// Format: APR `apr_fnmatch` escape prefix (`\`).
const FNM_BACKSLASH: u8 = b'\\';
/// Format: APR `apr_fnmatch` bracket open (`[`).
const FNM_BRACKET_OPEN: u8 = b'[';
/// Format: APR `apr_fnmatch` bracket close (`]`).
const FNM_BRACKET_CLOSE: u8 = b']';
/// Format: APR `apr_fnmatch` range separator (`-`).
const FNM_RANGE: u8 = b'-';
/// Format: APR `apr_fnmatch` bracket negation bytes (`!` and `^`).
const FNM_NEGATIONS: [u8; 2] = *b"!^";

/// One token of a compiled single-segment glob pattern (shared with the server's `SvnPolicy` evaluator).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GlobToken {
  /// Matches exactly this byte.
  Byte(u8),
  /// Matches any single byte (`?`).
  AnyByte,
  /// Matches any single byte whose bit is set (`[...]` character class; bit `byte & 63` in word `byte >> 6`).
  ByteSet([u64; BYTE_SET_WORDS]),
  /// Matches zero or more arbitrary bytes (`*`).
  Run,
  /// Never matches any segment (for example an unclosed `[` or trailing `\`).
  Never,
}

/// One segment of a compiled policy read rule ([`PrincipalRules::from_read_rules`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PolicySegment {
  /// An exact path segment.
  Literal(Box<[u8]>),
  /// Matches any single non-empty segment (`*`).
  AnyOne,
  /// Matches zero or more segments (`**`).
  AnyMany,
  /// Matches a single segment against compiled glob tokens.
  Glob(Box<[GlobToken]>),
}

/// One path-scoped read rule in definition order (earlier to later; later wins at the same depth).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadPathRule {
  /// The rule's path segments (empty means the repository root `/`).
  pub segments: Vec<PolicySegment>,
  /// Whether this rule grants read (`true`) or denies read (`false`).
  pub allow: bool,
}

/// Whether `byte` is present in the 256-bit membership table `bits`.
pub fn byte_set_contains(bits: &[u64; BYTE_SET_WORDS], byte: u8) -> bool {
  let word = usize::from(byte >> BYTE_WORD_SHIFT);
  let mask = 1u64 << u32::from(byte & BYTE_BIT_MASK);
  bits.get(word).is_some_and(|entry| (*entry & mask) != 0)
}

/// Whether a single non-run `token` matches `byte`.
fn token_matches_byte(token: GlobToken, byte: u8) -> bool {
  match token {
    GlobToken::Byte(expected) => byte == expected,
    GlobToken::AnyByte => true,
    GlobToken::ByteSet(bits) => byte_set_contains(&bits, byte),
    GlobToken::Run | GlobToken::Never => false,
  }
}

/// Whether compiled `tokens` match the path segment `name` whole (iterative two-pointer wildmatch, no recursion).
fn matches_tokens(tokens: &[GlobToken], name: &[u8]) -> bool {
  if tokens.contains(&GlobToken::Never) {
    return false;
  }
  let (mut ti, mut ni) = (0usize, 0usize);
  let mut star: Option<(usize, usize)> = None;
  while let Some(&byte) = name.get(ni) {
    match tokens.get(ti).copied() {
      Some(GlobToken::Run) => {
        ti = ti.saturating_add(1);
        star = Some((ti, ni));
      }
      Some(token) if token_matches_byte(token, byte) => {
        ti = ti.saturating_add(1);
        ni = ni.saturating_add(1);
      }
      _ => {
        let Some((saved_ti, saved_ni)) = star else {
          return false;
        };
        let next_ni = saved_ni.saturating_add(1);
        ti = saved_ti;
        ni = next_ni;
        star = Some((saved_ti, next_ni));
      }
    }
  }
  tokens
    .get(ti..)
    .is_some_and(|rest| rest.iter().all(|token| *token == GlobToken::Run))
}

/// A rule as placed on a node: its sequence number and what it gives the principal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mark {
  sequence: usize,
  access: Access,
}

/// The later of two rules, by sequence number (`combine_access`): the one defined last in the file wins.
fn later(held: Option<Mark>, offered: Option<Mark>) -> Option<Mark> {
  match (held, offered) {
    (Some(held), Some(offered)) => Some(if offered.sequence > held.sequence {
      offered
    } else {
      held
    }),
    (held, None) => held,
    (None, offered) => offered,
  }
}

/// One node of the tree (`authz.c` `node_t`).
#[derive(Clone, Debug)]
struct Node {
  /// The rule placed here, unless eclipsed.
  rule: Option<Mark>,
  /// The least access of the rules at and beneath this node; `Write` when there are none.
  least: Access,
  /// The most access of the rules at and beneath this node; `None` when there are none.
  most: Access,
  /// Highest rule sequence number at or beneath this node granting at least [`Access::Read`],
  /// populated by [`Tree::summarize`] so [`PrincipalRules::may_read_any_beneath`] handles `**`
  /// eclipsing exactly (`A-947` Round-18 `R17-W1`).
  max_read_seq: Option<usize>,
  literals: BTreeMap<Box<[u8]>, usize>,
  prefixes: BTreeMap<Box<[u8]>, usize>,
  suffixes: BTreeMap<Box<[u8]>, usize>,
  patterns: BTreeMap<Box<[u8]>, usize>,
  globs: BTreeMap<Box<[GlobToken]>, usize>,
  any_one: Option<usize>,
  any_many: Option<usize>,
  /// This node is a `**`, matched again at every level beneath its parent.
  repeats: bool,
}

impl Node {
  /// A node without rules or children.
  fn new(repeats: bool) -> Self {
    Self {
      rule: None,
      least: Access::Write,
      most: Access::None,
      max_read_seq: None,
      literals: BTreeMap::new(),
      prefixes: BTreeMap::new(),
      suffixes: BTreeMap::new(),
      patterns: BTreeMap::new(),
      globs: BTreeMap::new(),
      any_one: None,
      any_many: None,
      repeats,
    }
  }

  /// The child for `segment`, if there is one.
  fn child(&self, segment: &Segment) -> Option<usize> {
    match segment {
      Segment::Literal(bytes) => self.literals.get(bytes).copied(),
      Segment::Prefix(bytes) => self.prefixes.get(bytes).copied(),
      Segment::Suffix(bytes) => self.suffixes.get(bytes).copied(),
      Segment::Pattern(bytes) => self.patterns.get(bytes).copied(),
      Segment::AnyOne => self.any_one,
      Segment::AnyMany => self.any_many,
    }
  }

  /// The child for policy `segment`, if there is one.
  fn policy_child(&self, segment: &PolicySegment) -> Option<usize> {
    match segment {
      PolicySegment::Literal(bytes) => self.literals.get(bytes).copied(),
      PolicySegment::AnyOne => self.any_one,
      PolicySegment::AnyMany => self.any_many,
      PolicySegment::Glob(tokens) => self.globs.get(tokens).copied(),
    }
  }

  /// Makes `child` the child for `segment`.
  fn attach(&mut self, segment: &Segment, child: usize) {
    match segment {
      Segment::Literal(bytes) => {
        self.literals.insert(bytes.clone(), child);
      }
      Segment::Prefix(bytes) => {
        self.prefixes.insert(bytes.clone(), child);
      }
      Segment::Suffix(bytes) => {
        self.suffixes.insert(bytes.clone(), child);
      }
      Segment::Pattern(bytes) => {
        self.patterns.insert(bytes.clone(), child);
      }
      Segment::AnyOne => self.any_one = Some(child),
      Segment::AnyMany => self.any_many = Some(child),
    }
  }

  /// Makes `child` the child for policy `segment`.
  fn attach_policy(&mut self, segment: &PolicySegment, child: usize) {
    match segment {
      PolicySegment::Literal(bytes) => {
        self.literals.insert(bytes.clone(), child);
      }
      PolicySegment::AnyOne => self.any_one = Some(child),
      PolicySegment::AnyMany => self.any_many = Some(child),
      PolicySegment::Glob(tokens) => {
        self.globs.insert(tokens.clone(), child);
      }
    }
  }

  /// Every child.
  fn children(&self) -> impl Iterator<Item = usize> + '_ {
    self.single_segment_children().chain(self.any_many)
  }

  /// Immediate children matching strictly one segment at depth +1 (everything except `**`).
  fn single_segment_children(&self) -> impl Iterator<Item = usize> + '_ {
    self
      .literals
      .values()
      .chain(self.prefixes.values())
      .chain(self.suffixes.values())
      .chain(self.patterns.values())
      .chain(self.globs.values())
      .copied()
      .chain(self.any_one)
  }
}

/// What a walk knows at one level: the rule that decides it, and the least and most access at and beneath it.
#[derive(Clone, Copy, Debug)]
struct Level {
  rule: Option<Mark>,
  least: Access,
  most: Access,
}

impl Level {
  /// A level no node has reached yet.
  const EMPTY: Self = Self {
    rule: None,
    least: Access::Write,
    most: Access::None,
  };

  /// Takes in a node reached at this level (`add_next_node`).
  fn absorb(&mut self, node: &Node) {
    self.rule = later(self.rule, node.rule);
    self.least = self.least.min(node.least);
    self.most = self.most.max(node.most);
  }

  /// The access the deciding rule gives.
  fn access(self) -> Access {
    self.rule.map_or(Access::None, |mark| mark.access)
  }
}

/// The rules one principal meets in one repository, compiled to answer every path ([`super::Authz::rules`]).
#[derive(Clone, Debug)]
pub struct PrincipalRules {
  nodes: Vec<Node>,
  /// The access at every path and beneath it, when every rule for the principal gives the same.
  uniform: Option<Access>,
  /// The answer to a question without a path.
  anywhere: Access,
  /// How many answers the uniform access gave without a walk (the fast path's non-vacuity counter).
  uniform_answers: Cell<u64>,
}

impl PrincipalRules {
  /// Compiles the rules of `model` that apply to `principal` in `repository` (`create_user_authz`).
  pub(super) fn compile(model: &Model, repository: &[u8], principal: Principal<'_>) -> Self {
    let membership = Membership::of(model, principal);
    let mut tree = Tree {
      nodes: vec![Node::new(false)],
    };
    for (segments, mark) in chosen_rules(model, repository, principal, &membership) {
      tree.insert(segments, mark);
    }
    tree.place(
      ROOT,
      Mark {
        sequence: DEFAULT_SEQUENCE,
        access: Access::None,
      },
    );
    tree.trim();
    tree.summarize();
    let uniform = tree
      .nodes
      .get(ROOT)
      .and_then(|root| (root.least == root.most).then_some(root.least));
    let rights = global_rights_with(model, repository, principal, &membership);
    Self {
      nodes: tree.nodes,
      uniform,
      anywhere: rights.every_path.max(rights.some_path),
      uniform_answers: Cell::new(0),
    }
  }

  /// Compiles a principal's path-scoped rules using `default` at `/` and `allow_access` for
  /// `rule.allow == true` (deepest match wins, last-defined wins at equal depth).
  fn from_policy_rules(default: Access, rules: &[ReadPathRule], allow_access: Access) -> Self {
    let mut tree = Tree {
      nodes: vec![Node::new(false)],
    };
    for (index, rule) in rules.iter().enumerate() {
      let mark = Mark {
        sequence: index.saturating_add(1),
        access: if rule.allow {
          allow_access
        } else {
          Access::None
        },
      };
      tree.insert_policy(&rule.segments, mark);
    }
    tree.place(
      ROOT,
      Mark {
        sequence: DEFAULT_SEQUENCE,
        access: default,
      },
    );
    tree.trim();
    tree.trim_single_segment_wildcards();
    tree.summarize();
    let uniform = tree
      .nodes
      .get(ROOT)
      .and_then(|root| (root.least == root.most).then_some(root.least));
    let anywhere = tree.nodes.get(ROOT).map_or(Access::None, |root| root.most);
    Self {
      nodes: tree.nodes,
      uniform,
      anywhere,
      uniform_answers: Cell::new(0),
    }
  }

  /// Compiles a principal's path-scoped read rules directly from slates' `SvnPolicy` (deepest match wins,
  /// last-defined wins at equal depth, `default_read` governs `/` when unruled).
  pub fn from_read_rules(default_read: bool, rules: &[ReadPathRule]) -> Self {
    let default = if default_read {
      Access::Read
    } else {
      Access::None
    };
    Self::from_policy_rules(default, rules, Access::Read)
  }

  /// Compiles a principal's path-scoped `Delete` rules into a three-state [`PrincipalRules`] tree:
  /// `Access::Write` for explicit `Allow Delete`, `Access::None` for explicit `Deny Delete`, and
  /// `Access::Read` for unruled paths (which fall back to `Submit`).
  pub fn from_delete_rules(rules: &[ReadPathRule]) -> Self {
    Self::from_policy_rules(Access::Read, rules, Access::Write)
  }

  /// Rules denying every path (fail-closed default when a repository record is absent or unreadable).
  pub fn deny_all() -> Self {
    Self::from_read_rules(false, &[])
  }

  /// Whether every path in the repository (`/` and every descendant beneath it) is guaranteed at
  /// least [`Access::Read`]. Returns `false` whenever `/` itself is unreadable or any narrower
  /// rule (literal or glob) denies or restricts any path beneath `/`.
  pub fn grants_all(&self) -> bool {
    if let Some(uniform) = self.uniform {
      return uniform >= Access::Read;
    }
    let Some(root) = self.nodes.get(ROOT) else {
      return false;
    };
    let root_access = root.rule.map_or(Access::None, |mark| mark.access);
    root_access >= Access::Read && root.least >= Access::Read
  }

  /// What the principal may do at `path`.
  pub fn access(&self, path: RepositoryPath<'_>) -> Access {
    if let Some(uniform) = self.uniform_answer() {
      return uniform;
    }
    self.walk(path).access()
  }

  /// What the principal may do at `path` and everywhere beneath it (`svn_authz_recursive`): the least access among the
  /// path's and that of every rule that could govern a path beneath it.
  pub fn access_beneath(&self, path: RepositoryPath<'_>) -> Access {
    if let Some(uniform) = self.uniform_answer() {
      return uniform;
    }
    let level = self.walk(path);
    level.least.min(level.access())
  }

  /// Whether the principal may read `path` itself or any canonical descendant beneath `path`
  /// (`A-947` Round-18 `R17-W1`, Round-19 `R18-W2`): runs an exact bounded trie-frontier witness
  /// search handling repeating `**` eclipses, eclipsed single-segment globs, cross-branch `**`
  /// rules, and literal + wildcard interactions, failing closed (`false`) if the derived scratch
  /// budget is exceeded.
  pub fn may_read_any_beneath(&self, path: RepositoryPath<'_>) -> bool {
    if let Some(uniform) = self.uniform_answer() {
      return uniform >= Access::Read;
    }
    let (start, level) = self.walk_with_nodes(path);
    if level.access() >= Access::Read {
      return true;
    }
    if !self.frontier_can_reach_read(&start) {
      return false;
    }
    self.search_readable_descendant(start)
  }

  /// Highest deny-rule sequence among repeating (`**`) nodes in `frontier`; every strict
  /// descendant inherits these repeating nodes and therefore needs a strictly newer read rule.
  fn repeating_deny_floor(&self, frontier: &[usize]) -> Option<usize> {
    frontier
      .iter()
      .filter_map(|&id| self.nodes.get(id))
      .filter(|node| node.repeats)
      .filter_map(|node| node.rule)
      .filter(|mark| mark.access < Access::Read)
      .map(|mark| mark.sequence)
      .max()
  }

  /// Sound early pruning check: whether any repeating node or child of `frontier` holds a read
  /// rule strictly newer than [`Self::repeating_deny_floor`].
  fn frontier_can_reach_read(&self, frontier: &[usize]) -> bool {
    let floor = self.repeating_deny_floor(frontier);
    frontier
      .iter()
      .filter_map(|&id| self.nodes.get(id))
      .any(|node| {
        (node.repeats && node.max_read_seq > floor)
          || node
            .children()
            .filter_map(|child| self.nodes.get(child))
            .any(|child| child.max_read_seq > floor)
      })
  }

  /// Whether any non-literal conditional edge or unconditional edge (`*` / `**`) leaving
  /// `frontier` can reach a read rule strictly newer than `floor`.
  fn has_non_literal_read_opportunity(&self, frontier: &[usize], floor: Option<usize>) -> bool {
    frontier
      .iter()
      .filter_map(|&id| self.nodes.get(id))
      .any(|node| {
        let unconditional = (node.repeats && node.max_read_seq > floor)
          || node
            .any_one
            .and_then(|child| self.nodes.get(child))
            .is_some_and(|child| child.max_read_seq > floor);
        unconditional
          || node
            .prefixes
            .values()
            .chain(node.suffixes.values())
            .chain(node.patterns.values())
            .chain(node.globs.values())
            .filter_map(|&child| self.nodes.get(child))
            .any(|child| child.max_read_seq > floor)
      })
  }

  /// Computes the next frontier and level reached by a non-literal segment matching `extra`
  /// conditional edges plus all unconditional (`*` and repeating `**`) edges from `current`.
  fn descend_non_literal(&self, current: &[usize], extra: &[usize]) -> (Vec<usize>, Level) {
    let mut here = Level::EMPTY;
    let mut next = Vec::new();
    for &id in current {
      let Some(node) = self.nodes.get(id) else {
        continue;
      };
      if let Some(child) = node.any_one {
        self.reach(child, &mut here, &mut next);
      }
      if node.repeats {
        self.reach(id, &mut here, &mut next);
      }
    }
    for &target in extra {
      self.reach(target, &mut here, &mut next);
    }
    next.sort_unstable();
    next.dedup();
    (next, here)
  }

  /// Bounded BFS over reachable canonical trie frontiers starting at `start`.
  fn search_readable_descendant(&self, start: Vec<usize>) -> bool {
    let cap = frontier_state_budget(self.nodes.len());
    let mut visited: BTreeSet<Vec<usize>> = BTreeSet::new();
    let mut queue: VecDeque<Vec<usize>> = VecDeque::new();
    visited.insert(start.clone());
    queue.push_back(start);
    while let Some(frontier) = queue.pop_front() {
      match self.expand_frontier(&frontier) {
        FrontierStep::FoundRead => return true,
        FrontierStep::BudgetExceeded => return false,
        FrontierStep::Next(nexts) => {
          for next in nexts {
            if visited.contains(&next) {
              continue;
            }
            if visited.len() >= cap {
              return false;
            }
            visited.insert(next.clone());
            queue.push_back(next);
          }
        }
      }
    }
    false
  }

  /// Collects every distinct valid literal segment leaving `frontier`.
  fn frontier_literals<'a>(&'a self, frontier: &[usize]) -> BTreeSet<&'a [u8]> {
    frontier
      .iter()
      .filter_map(|&id| self.nodes.get(id))
      .flat_map(|node| node.literals.keys().map(|lit| lit.as_ref()))
      .filter(|lit| !literal_is_unmatchable(lit))
      .collect()
  }

  /// Collects every non-literal single-segment edge leaving `frontier`, compiled into `GlobToken`s.
  fn frontier_pattern_edges(&self, frontier: &[usize]) -> Vec<(Vec<GlobToken>, usize)> {
    let mut out = Vec::new();
    for &id in frontier {
      let Some(node) = self.nodes.get(id) else {
        continue;
      };
      collect_node_pattern_edges(node, &mut out);
    }
    out
  }

  /// Expands one canonical `frontier` across literal edges, unconditional edges, and bounded
  /// single-segment pattern-product transitions.
  fn expand_frontier(&self, frontier: &[usize]) -> FrontierStep {
    let mut nexts = Vec::new();
    let literals = self.frontier_literals(frontier);
    for lit in &literals {
      let (next, here) = self.descend(frontier, lit, Level::EMPTY);
      if here.access() >= Access::Read {
        return FrontierStep::FoundRead;
      }
      if self.frontier_can_reach_read(&next) {
        nexts.push(next);
      }
    }
    let floor = self.repeating_deny_floor(frontier);
    if !self.has_non_literal_read_opportunity(frontier, floor) {
      return FrontierStep::Next(nexts);
    }
    let patterns = self.frontier_pattern_edges(frontier);
    if patterns.is_empty() {
      let (next, here) = self.descend_non_literal(frontier, &[]);
      if here.access() >= Access::Read {
        return FrontierStep::FoundRead;
      }
      if self.frontier_can_reach_read(&next) {
        nexts.push(next);
      }
      return FrontierStep::Next(nexts);
    }
    self.search_segment_patterns(frontier, &literals, &patterns, nexts)
  }

  /// Runs a bounded single-segment byte-automaton product over `patterns` (excluding `literals`)
  /// to enumerate every reachable non-literal next frontier from `frontier`.
  fn search_segment_patterns(
    &self,
    frontier: &[usize],
    literals: &BTreeSet<&[u8]>,
    patterns: &[(Vec<GlobToken>, usize)],
    mut nexts: Vec<Vec<usize>>,
  ) -> FrontierStep {
    let lit_trie = LiteralTrie::from_literals(literals);
    let nfa = PatternNfa::from_edges(patterns);
    let reps = nfa.alphabet_representatives(&lit_trie);
    let cap = segment_state_budget(nfa.words);
    let start = SegState {
      nfa: nfa.initial_bits(),
      utf8: Utf8State::Ready,
      dot: DotState::Empty,
      lit: lit_trie.root(),
    };
    let mut visited: BTreeSet<SegState> = BTreeSet::new();
    let mut queue: VecDeque<SegState> = VecDeque::new();
    let mut seen_subsets: BTreeSet<Vec<usize>> = BTreeSet::new();
    visited.insert(start.clone());
    queue.push_back(start);
    while let Some(state) = queue.pop_front() {
      if state.utf8 == Utf8State::Ready
        && state.dot == DotState::Valid
        && !lit_trie.is_terminal(state.lit)
      {
        let matched = nfa.matched_targets(&state.nfa);
        if seen_subsets.insert(matched.clone()) {
          let (next, here) = self.descend_non_literal(frontier, &matched);
          if here.access() >= Access::Read {
            return FrontierStep::FoundRead;
          }
          if self.frontier_can_reach_read(&next) {
            nexts.push(next);
          }
        }
      }
      if !enqueue_seg_neighbors(
        &state,
        &nfa,
        &lit_trie,
        &reps,
        cap,
        &mut visited,
        &mut queue,
      ) {
        return FrontierStep::BudgetExceeded;
      }
    }
    FrontierStep::Next(nexts)
  }

  /// What the principal may do somewhere in the repository, as Subversion answers a question without a path: the most
  /// access any rule for the principal gives.
  pub fn access_anywhere(&self) -> Access {
    self.anywhere
  }

  /// The access at every path and beneath it, when every rule for the principal gives the same: then a server answers
  /// every question with one comparison and asks nothing per path.
  pub fn uniform(&self) -> Option<Access> {
    self.uniform
  }

  /// How many answers [`Self::access`] and [`Self::access_beneath`] gave from [`Self::uniform`] without a walk.
  pub fn uniform_answers(&self) -> u64 {
    self.uniform_answers.get()
  }

  /// The uniform access, counted, if there is one.
  fn uniform_answer(&self) -> Option<Access> {
    let uniform = self.uniform?;
    self
      .uniform_answers
      .set(self.uniform_answers.get().saturating_add(1));
    Some(uniform)
  }

  /// The level that decides `path` (`init_lockup_state` and `lookup`; the root, with no segments, is the level before
  /// the first segment).
  fn walk(&self, path: RepositoryPath<'_>) -> Level {
    self.walk_with_nodes(path).1
  }

  /// The active nodes and deciding level at `path`.
  fn walk_with_nodes(&self, path: RepositoryPath<'_>) -> (Vec<usize>, Level) {
    let Some(root) = self.nodes.get(ROOT) else {
      return (Vec::new(), Level::EMPTY);
    };
    let mut level = Level {
      rule: root.rule,
      least: root.least,
      most: root.most,
    };
    let mut current = vec![ROOT];
    if let Some(many) = root.any_many
      && let Some(many_node) = self.nodes.get(many)
    {
      level.rule = later(level.rule, many_node.rule);
      current.push(many);
    }
    for name in path.segments() {
      if current.is_empty() {
        break;
      }
      let (next, here) = self.descend(&current, name, level);
      current = next;
      level = here;
    }
    (current, level)
  }

  /// The nodes and the level that the segment `name` reaches from `current`, whose level is `above`.
  fn descend(&self, current: &[usize], name: &[u8], above: Level) -> (Vec<usize>, Level) {
    let mut here = Level::EMPTY;
    let mut next = Vec::new();
    for node in current {
      self.step(*node, name, &mut here, &mut next);
    }
    if here.rule.is_none() {
      let inherited = above.access();
      here.rule = above.rule;
      here.least = here.least.min(inherited);
      here.most = here.most.max(inherited);
    }
    next.sort_unstable();
    next.dedup();
    (next, here)
  }

  /// Every child of `id` that `name` matches, and `id` itself when it is a `**`.
  fn step(&self, id: usize, name: &[u8], here: &mut Level, next: &mut Vec<usize>) {
    let Some(node) = self.nodes.get(id) else {
      return;
    };
    let exact = node.literals.get(name).copied();
    for child in exact.into_iter().chain(node.any_one) {
      self.reach(child, here, next);
    }
    if node.repeats {
      self.reach(id, here, next);
    }
    self.step_patterns(node, name, here, next);
  }

  /// The prefix, suffix, pattern and policy-glob children of `node` that `name` matches.
  fn step_patterns(&self, node: &Node, name: &[u8], here: &mut Level, next: &mut Vec<usize>) {
    let matched = matching_prefixes(node, name)
      .chain(matching_suffixes(node, name))
      .chain(matching_patterns(node, name))
      .chain(matching_globs(node, name));
    for child in matched {
      self.reach(child, here, next);
    }
  }

  /// Takes in the node `id`, and its `**` child, which matches no segment at all (`add_next_node`).
  fn reach(&self, id: usize, here: &mut Level, next: &mut Vec<usize>) {
    let Some(node) = self.nodes.get(id) else {
      return;
    };
    here.absorb(node);
    next.push(id);
    if let Some(many) = node.any_many
      && let Some(many_node) = self.nodes.get(many)
    {
      here.absorb(many_node);
      next.push(many);
    }
  }
}

/// The prefix children of `node` whose prefix `name` starts with (`add_prefix_matches`): one lookup per length of
/// `name`, none when there are no prefixes.
fn matching_prefixes<'n>(node: &'n Node, name: &'n [u8]) -> impl Iterator<Item = usize> + 'n {
  let longest = if node.prefixes.is_empty() {
    0
  } else {
    name.len()
  };
  (1..=longest).filter_map(move |length| {
    name
      .get(..length)
      .and_then(|head| node.prefixes.get(head))
      .copied()
  })
}

/// The suffix children of `node` whose suffix `name` ends with: one lookup per length of `name`, none when there are
/// no suffixes. The segment is never reversed in place (module documentation of `authz`, item 2).
fn matching_suffixes<'n>(node: &'n Node, name: &'n [u8]) -> impl Iterator<Item = usize> + 'n {
  let starts = if node.suffixes.is_empty() {
    0
  } else {
    name.len()
  };
  (0..starts).filter_map(move |start| {
    name
      .get(start..)
      .and_then(|tail| node.suffixes.get(tail))
      .copied()
  })
}

/// The pattern children of `node` that `name` matches (`add_complex_matches`).
fn matching_patterns<'n>(node: &'n Node, name: &'n [u8]) -> impl Iterator<Item = usize> + 'n {
  node
    .patterns
    .iter()
    .filter(move |(pattern, _)| glob::fnmatch(pattern, name))
    .map(|(_, child)| *child)
}

/// The compiled policy-glob children of `node` that `name` matches.
fn matching_globs<'n>(node: &'n Node, name: &'n [u8]) -> impl Iterator<Item = usize> + 'n {
  node
    .globs
    .iter()
    .filter(move |(tokens, _)| matches_tokens(tokens, name))
    .map(|(_, child)| *child)
}

/// Whether `tokens` is a non-empty single-segment wildcard matching every non-empty segment
/// (`*` or `***`, composed solely of [`GlobToken::Run`]).
fn is_run_only_glob(tokens: &[GlobToken]) -> bool {
  !tokens.is_empty() && tokens.iter().all(|token| *token == GlobToken::Run)
}

/// Whether a literal segment can never match any canonical Subversion path segment (empty, `"."`,
/// `".."`, `'/'`, ASCII control bytes `0x00..=0x1F` / `0x7F`, or invalid UTF-8).
fn literal_is_unmatchable(bytes: &[u8]) -> bool {
  bytes.is_empty()
    || bytes == b"."
    || bytes == b".."
    || bytes
      .iter()
      .any(|byte| byte.is_ascii_control() || *byte == b'/')
    || std::str::from_utf8(bytes).is_err()
}

/// Whether a policy rule contains an unmatchable segment (invalid literal, empty glob, or
/// `GlobToken::Never`).
fn rule_is_unmatchable(segments: &[PolicySegment]) -> bool {
  segments.iter().any(|segment| match segment {
    PolicySegment::Glob(tokens) => tokens.is_empty() || tokens.contains(&GlobToken::Never),
    PolicySegment::Literal(bytes) => literal_is_unmatchable(bytes),
    PolicySegment::AnyOne | PolicySegment::AnyMany => false,
  })
}

/// The tree while it is built.
struct Tree {
  nodes: Vec<Node>,
}

impl Tree {
  /// Places `mark` at the node for `segments`, making the nodes on the way (`insert_path`).
  fn insert(&mut self, segments: &[Segment], mark: Mark) {
    let mut node = ROOT;
    for segment in segments {
      node = self.child(node, segment);
    }
    self.place(node, mark);
  }

  /// Places `mark` at the node for policy `segments`, collapsing adjacent `**` segments and skipping
  /// rules containing [`GlobToken::Never`].
  fn insert_policy(&mut self, segments: &[PolicySegment], mark: Mark) {
    if rule_is_unmatchable(segments) {
      return;
    }
    let mut node = ROOT;
    let mut prev_many = false;
    for segment in segments {
      let is_many = matches!(segment, PolicySegment::AnyMany);
      if prev_many && is_many {
        continue;
      }
      prev_many = is_many;
      node = self.policy_child(node, segment);
    }
    self.place(node, mark);
  }

  /// The child of `node` for policy `segment`, made if missing. A child always comes after its parent in `nodes`.
  fn policy_child(&mut self, node: usize, segment: &PolicySegment) -> usize {
    if let Some(existing) = self
      .nodes
      .get(node)
      .and_then(|parent| parent.policy_child(segment))
    {
      return existing;
    }
    let made = self.nodes.len();
    self
      .nodes
      .push(Node::new(matches!(segment, PolicySegment::AnyMany)));
    if let Some(parent) = self.nodes.get_mut(node) {
      parent.attach_policy(segment, made);
    }
    made
  }

  /// The child of `node` for `segment`, made if missing. A child always comes after its parent in `nodes`.
  fn child(&mut self, node: usize, segment: &Segment) -> usize {
    if let Some(existing) = self
      .nodes
      .get(node)
      .and_then(|parent| parent.child(segment))
    {
      return existing;
    }
    let made = self.nodes.len();
    self
      .nodes
      .push(Node::new(matches!(segment, Segment::AnyMany)));
    if let Some(parent) = self.nodes.get_mut(node) {
      parent.attach(segment, made);
    }
    made
  }

  /// Places `mark` at `node` unless a later rule is there.
  fn place(&mut self, node: usize, mark: Mark) {
    if let Some(slot) = self.nodes.get_mut(node) {
      slot.rule = later(slot.rule, Some(mark));
    }
  }

  /// Takes out every rule a later `**` rule above it eclipses (`trim_tree`): a node's rule goes when a `**` child of
  /// it or of a node above it holds a later rule.
  fn trim(&mut self) {
    let mut pending: Vec<(usize, Option<usize>)> = vec![(ROOT, None)];
    while let Some((id, eclipsing)) = pending.pop() {
      let Some(node) = self.nodes.get(id) else {
        continue;
      };
      let own = node
        .any_many
        .and_then(|many| self.nodes.get(many))
        .and_then(|many| many.rule)
        .map(|mark| mark.sequence);
      let latest = eclipsing.max(own);
      let children: Vec<usize> = node.children().collect();
      if let Some(node) = self.nodes.get_mut(id)
        && node.rule.is_some_and(|mark| Some(mark.sequence) < latest)
      {
        node.rule = None;
      }
      pending.extend(children.into_iter().map(|child| (child, latest)));
    }
  }

  /// Highest rule sequence among immediate `*`, [`GlobToken::Run`]-only glob, or all-`*`
  /// `fnmatch` pattern children of `node` that match every non-empty segment at depth +1.
  fn single_wildcard_sequence(&self, node: &Node) -> Option<usize> {
    let star_seq = node
      .any_one
      .and_then(|child| self.nodes.get(child))
      .and_then(|child| child.rule)
      .map(|mark| mark.sequence);
    let glob_seq = node
      .globs
      .iter()
      .filter(|(tokens, _)| is_run_only_glob(tokens))
      .filter_map(|(_, &child)| self.nodes.get(child))
      .filter_map(|child| child.rule)
      .map(|mark| mark.sequence)
      .max();
    let pat_seq = node
      .patterns
      .iter()
      .filter(|(pat, _)| !pat.is_empty() && pat.iter().all(|byte| *byte == FNM_STAR))
      .filter_map(|(_, &child)| self.nodes.get(child))
      .filter_map(|child| child.rule)
      .map(|mark| mark.sequence)
      .max();
    star_seq.max(glob_seq).max(pat_seq)
  }

  /// Clears rules on immediate single-segment `children` strictly older than `eclipsing`.
  fn clear_eclipsed_children(&mut self, children: &[usize], eclipsing: usize) {
    for &child_id in children {
      if let Some(child) = self.nodes.get_mut(child_id)
        && child.rule.is_some_and(|mark| mark.sequence < eclipsing)
      {
        child.rule = None;
      }
    }
  }

  /// Takes out immediate single-segment child rules eclipsed by a later same-level `*` or
  /// [`GlobToken::Run`]-only glob child (without touching `**` children or deeper descendants),
  /// so `[Allow Read /a, Deny Read :glob:/*]` does not over-approximate `access_anywhere()`.
  fn trim_single_segment_wildcards(&mut self) {
    for id in 0..self.nodes.len() {
      let Some((eclipsing, children)) = self.nodes.get(id).and_then(|node| {
        let eclipsing = self.single_wildcard_sequence(node)?;
        Some((
          eclipsing,
          node.single_segment_children().collect::<Vec<_>>(),
        ))
      }) else {
        continue;
      };
      self.clear_eclipsed_children(&children, eclipsing);
    }
  }

  /// Sets every node's least and most access and `max_read_seq` over its subtree (`finalize_tree`),
  /// children before parents.
  fn summarize(&mut self) {
    for id in (0..self.nodes.len()).rev() {
      let Some(node) = self.nodes.get(id) else {
        continue;
      };
      let (mut least, mut most) = node.rule.map_or((Access::Write, Access::None), |mark| {
        (mark.access, mark.access)
      });
      let mut max_read_seq = node
        .rule
        .filter(|mark| mark.access >= Access::Read)
        .map(|mark| mark.sequence);
      for child in node.children() {
        if let Some(child) = self.nodes.get(child) {
          least = least.min(child.least);
          most = most.max(child.most);
          max_read_seq = max_read_seq.max(child.max_read_seq);
        }
      }
      if let Some(node) = self.nodes.get_mut(id) {
        node.least = least;
        node.most = most;
        node.max_read_seq = max_read_seq;
      }
    }
  }
}

/// The groups a principal belongs to.
struct Membership {
  groups: Vec<bool>,
}

impl Membership {
  /// The groups of `principal`; the anonymous user belongs to none.
  fn of(model: &Model, principal: Principal<'_>) -> Self {
    Self {
      groups: match principal {
        Principal::Anonymous => Vec::new(),
        Principal::User(user) => model.groups().membership(user),
      },
    }
  }

  /// Whether the principal belongs to `group`.
  fn contains(&self, group: usize) -> bool {
    self.groups.get(group).copied().unwrap_or(false)
  }
}

/// What `acl` gives `principal`, if it speaks for the principal at all (`svn_authz__get_acl_access`): the anonymous
/// user's entry for the anonymous user; for an authenticated user, the `$authenticated` entry and every entry that
/// names the user or a group of the user's, or inverted, does not, combined.
fn acl_access(acl: &Acl, principal: Principal<'_>, membership: &Membership) -> Option<Access> {
  match principal {
    Principal::Anonymous => acl.anonymous,
    Principal::User(user) => acl
      .entries
      .iter()
      .filter(|entry| {
        let named = match &entry.selector {
          Selector::User(name) => **name == *user,
          Selector::Group(group) => membership.contains(*group),
        };
        named != entry.inverted
      })
      .fold(acl.authenticated, |held, entry| {
        Some(held.map_or(entry.access, |held| held.max(entry.access)))
      }),
  }
}

/// The rules that apply to `principal` in `repository`, one per path: where a global section and the repository's own
/// have one path, the repository's if it speaks for the principal and the global one otherwise (`create_user_authz`,
/// 1.14.1, issue 4762).
fn chosen_rules<'m>(
  model: &'m Model,
  repository: &[u8],
  principal: Principal<'_>,
  membership: &Membership,
) -> Vec<(&'m [Segment], Mark)> {
  let mut paths: BTreeMap<&'m [Segment], (Option<Mark>, Option<Mark>)> = BTreeMap::new();
  for acl in model.acls() {
    let global = acl.repository.is_empty();
    if !global && *acl.repository != *repository {
      continue;
    }
    let Some(access) = acl_access(acl, principal, membership) else {
      continue;
    };
    let mark = Mark {
      sequence: acl.sequence,
      access,
    };
    let (global_mark, own_mark) = paths.entry(&acl.segments).or_default();
    if global {
      *global_mark = Some(mark);
    } else {
      *own_mark = Some(mark);
    }
  }
  paths
    .into_iter()
    .filter_map(|(segments, (global, own))| own.or(global).map(|mark| (segments, mark)))
    .collect()
}

/// Accumulated rights (`authz.h` `authz_rights_t`).
#[derive(Clone, Copy, Debug)]
struct Rights {
  least: Access,
  most: Access,
}

impl Rights {
  /// Rights before any rule (`init_rights`).
  const UNSET: Self = Self {
    least: Access::Write,
    most: Access::None,
  };

  /// These rights with one more rule's `access` (`update_rights`).
  fn with(self, access: Access) -> Self {
    Self {
      least: self.least.min(access),
      most: self.most.max(access),
    }
  }

  /// These rights and `other` together (`combine_rights`).
  fn combined(self, other: Self) -> Self {
    Self {
      least: self.least.min(other.least),
      most: self.most.max(other.most),
    }
  }
}

/// Rights accumulated over rules, as `update_global_rights` keeps them: for rules naming no repository, and for rules
/// naming the repository asked about.
#[derive(Clone, Copy, Debug)]
struct Accumulated {
  any: Rights,
  named: Option<Rights>,
}

impl Accumulated {
  /// Accumulates `rules`, each a rule's repository and the access it gives, for `repository`.
  fn of<'r>(rules: impl Iterator<Item = (&'r [u8], Access)>, repository: &[u8]) -> Self {
    let mut accumulated = Self {
      any: Rights::UNSET,
      named: None,
    };
    for (rule_repository, access) in rules {
      if rule_repository.is_empty() {
        accumulated.any = accumulated.any.with(access);
      } else if rule_repository == repository {
        accumulated.named = Some(accumulated.named.unwrap_or(Rights::UNSET).with(access));
      }
    }
    accumulated
  }

  /// The rights for `repository`, and whether they are explicit (`resolve_global_rights`).
  fn resolve(self, repository: &[u8]) -> (Rights, bool) {
    if repository.is_empty() {
      return (self.any, true);
    }
    match self.named {
      Some(named) => (named.combined(self.any), true),
      None => (self.any, false),
    }
  }
}

/// What `principal` may do anywhere in `repository`, as Subversion accumulates it (`svn_authz__get_global_rights`).
pub(super) fn global_rights(
  model: &Model,
  repository: &[u8],
  principal: Principal<'_>,
) -> GlobalRights {
  let membership = Membership::of(model, principal);
  global_rights_with(model, repository, principal, &membership)
}

/// [`global_rights`] with the principal's groups known.
fn global_rights_with(
  model: &Model,
  repository: &[u8],
  principal: Principal<'_>,
  membership: &Membership,
) -> GlobalRights {
  let (rights, explicit) = match principal {
    Principal::Anonymous => anonymous_rights(model, repository),
    Principal::User(user) => user_rights(model, repository, user, membership),
  };
  GlobalRights {
    every_path: rights.least,
    some_path: rights.most,
    explicit,
  }
}

/// The rules' repositories and the access each gives, where `pick` finds one.
fn picked(
  model: &Model,
  pick: impl Fn(&Acl) -> Option<Access>,
) -> impl Iterator<Item = (&[u8], Access)> {
  model
    .acls()
    .iter()
    .filter_map(move |acl| pick(acl).map(|access| (&*acl.repository, access)))
}

/// The anonymous user's rights: from every rule that speaks for it.
fn anonymous_rights(model: &Model, repository: &[u8]) -> (Rights, bool) {
  if !model.acls().iter().any(|acl| acl.anonymous.is_some()) {
    let nothing = Rights {
      least: Access::None,
      most: Access::None,
    };
    return (nothing, false);
  }
  Accumulated::of(picked(model, |acl| acl.anonymous), repository).resolve(repository)
}

/// An authenticated user's rights: from the rules that speak for the user when the file names the user, else from its
/// inverted entries; then with every authenticated user's.
fn user_rights(
  model: &Model,
  repository: &[u8],
  user: &[u8],
  membership: &Membership,
) -> (Rights, bool) {
  let principal = Principal::User(user);
  let own = if model.knows(user) {
    Some(
      Accumulated::of(
        picked(model, |acl| acl_access(acl, principal, membership)),
        repository,
      )
      .resolve(repository),
    )
  } else if model.acls().iter().any(|acl| acl.inverted.is_some()) {
    Some(Accumulated::of(picked(model, |acl| acl.inverted), repository).resolve(repository))
  } else {
    None
  };
  if !model.acls().iter().any(|acl| acl.authenticated.is_some()) {
    return own.unwrap_or((Rights::UNSET, false));
  }
  let (everyone, everyone_explicit) =
    Accumulated::of(picked(model, |acl| acl.authenticated), repository).resolve(repository);
  match own {
    Some((rights, explicit)) => (rights.combined(everyone), explicit || everyone_explicit),
    None => (everyone, everyone_explicit),
  }
}

/// Outcome of expanding one canonical trie frontier in [`PrincipalRules::may_read_any_beneath`].
enum FrontierStep {
  /// A reachable canonical path grants at least [`Access::Read`].
  FoundRead,
  /// Reachable next frontiers that may still lead to a read rule.
  Next(Vec<Vec<usize>>),
  /// Derived scratch state cap exceeded; caller fails closed (`false`).
  BudgetExceeded,
}

/// Shape: `visited` set and BFS `queue` each hold one copy of every live witness state.
const BFS_STATE_COPIES: usize = 2;

/// Derived cap on canonical trie frontiers explored by [`PrincipalRules::search_readable_descendant`],
/// sizing `visited` + `queue` scratch memory inside [`WITNESS_SCRATCH_BYTES`].
fn frontier_state_budget(node_count: usize) -> usize {
  let frontier_bytes = node_count
    .max(1)
    .saturating_mul(size_of::<usize>())
    .saturating_add(size_of::<Vec<usize>>());
  let per_state = frontier_bytes.saturating_mul(BFS_STATE_COPIES).max(1);
  WITNESS_SCRATCH_BYTES
    .checked_div(per_state)
    .unwrap_or(1)
    .max(1)
}

/// Derived cap on single-segment automaton states explored by [`PrincipalRules::search_segment_patterns`],
/// sizing `visited` + `queue` scratch memory inside [`WITNESS_SCRATCH_BYTES`].
fn segment_state_budget(nfa_words: usize) -> usize {
  let nfa_bytes = nfa_words
    .saturating_mul(size_of::<u64>())
    .saturating_add(size_of::<SegState>());
  let per_state = nfa_bytes.saturating_mul(BFS_STATE_COPIES).max(1);
  WITNESS_SCRATCH_BYTES
    .checked_div(per_state)
    .unwrap_or(1)
    .max(1)
}

/// RFC 3629 §4 UTF-8 + canonical Subversion segment validity state (rejects `'/'` and ASCII
/// control bytes `0x00..=0x1F` / `0x7F`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Utf8State {
  Ready,
  Cont1,
  Cont2,
  Cont3,
  ContE0,
  ContEd,
  ContF0,
  ContF4,
}

/// Advances `state` by one segment `byte`, returning `None` for bytes invalid in canonical UTF-8
/// Subversion path segments.
fn utf8_step(state: Utf8State, byte: u8) -> Option<Utf8State> {
  match state {
    Utf8State::Ready => utf8_lead_step(byte),
    Utf8State::Cont1 => (UTF8_CONT_MIN..=UTF8_CONT_MAX)
      .contains(&byte)
      .then_some(Utf8State::Ready),
    Utf8State::Cont2 => (UTF8_CONT_MIN..=UTF8_CONT_MAX)
      .contains(&byte)
      .then_some(Utf8State::Cont1),
    Utf8State::Cont3 => (UTF8_CONT_MIN..=UTF8_CONT_MAX)
      .contains(&byte)
      .then_some(Utf8State::Cont2),
    Utf8State::ContE0 => (UTF8_E0_SECOND_MIN..=UTF8_CONT_MAX)
      .contains(&byte)
      .then_some(Utf8State::Cont1),
    Utf8State::ContEd => (UTF8_CONT_MIN..=UTF8_ED_SECOND_MAX)
      .contains(&byte)
      .then_some(Utf8State::Cont1),
    Utf8State::ContF0 => (UTF8_F0_SECOND_MIN..=UTF8_CONT_MAX)
      .contains(&byte)
      .then_some(Utf8State::Cont2),
    Utf8State::ContF4 => (UTF8_CONT_MIN..=UTF8_F4_SECOND_MAX)
      .contains(&byte)
      .then_some(Utf8State::Cont2),
  }
}

/// Lead-byte step of [`utf8_step`] from [`Utf8State::Ready`].
fn utf8_lead_step(byte: u8) -> Option<Utf8State> {
  match byte {
    ASCII_PRINT_MIN..=ASCII_PRINT_MAX if byte != glob::SLASH => Some(Utf8State::Ready),
    UTF8_LEAD2_MIN..=UTF8_LEAD2_MAX => Some(Utf8State::Cont1),
    UTF8_LEAD3_E0 => Some(Utf8State::ContE0),
    UTF8_LEAD3_PLAIN_LOW_MIN..=UTF8_LEAD3_PLAIN_LOW_MAX
    | UTF8_LEAD3_PLAIN_HIGH_MIN..=UTF8_LEAD3_MAX => Some(Utf8State::Cont2),
    UTF8_LEAD3_ED => Some(Utf8State::ContEd),
    UTF8_LEAD4_F0 => Some(Utf8State::ContF0),
    UTF8_LEAD4_PLAIN_MIN..=UTF8_LEAD4_PLAIN_MAX => Some(Utf8State::Cont3),
    UTF8_LEAD4_MAX => Some(Utf8State::ContF4),
    _ => None,
  }
}

/// Coarsest RFC 3629 §4 + dot-guard byte role distinguishing bytes across all [`utf8_step`] and
/// [`dot_step`] transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Utf8Class {
  Dot,
  Ascii,
  ContLow,
  ContMid,
  ContHigh,
  Lead2,
  Lead3E0,
  Lead3Plain,
  Lead3Ed,
  Lead4F0,
  Lead4Plain,
  Lead4Max,
}

/// Coarsest UTF-8 role class distinguishing `byte` across all [`utf8_step`] transitions (`None` for
/// bytes invalid in every state).
fn utf8_byte_class(byte: u8) -> Option<Utf8Class> {
  match byte {
    b'.' => Some(Utf8Class::Dot),
    ASCII_PRINT_MIN..=ASCII_PRINT_MAX if byte != glob::SLASH => Some(Utf8Class::Ascii),
    UTF8_CONT_MIN..=UTF8_F4_SECOND_MAX => Some(Utf8Class::ContLow),
    UTF8_F0_SECOND_MIN..=UTF8_ED_SECOND_MAX => Some(Utf8Class::ContMid),
    UTF8_E0_SECOND_MIN..=UTF8_CONT_MAX => Some(Utf8Class::ContHigh),
    UTF8_LEAD2_MIN..=UTF8_LEAD2_MAX => Some(Utf8Class::Lead2),
    UTF8_LEAD3_E0 => Some(Utf8Class::Lead3E0),
    UTF8_LEAD3_PLAIN_LOW_MIN..=UTF8_LEAD3_PLAIN_LOW_MAX
    | UTF8_LEAD3_PLAIN_HIGH_MIN..=UTF8_LEAD3_MAX => Some(Utf8Class::Lead3Plain),
    UTF8_LEAD3_ED => Some(Utf8Class::Lead3Ed),
    UTF8_LEAD4_F0 => Some(Utf8Class::Lead4F0),
    UTF8_LEAD4_PLAIN_MIN..=UTF8_LEAD4_PLAIN_MAX => Some(Utf8Class::Lead4Plain),
    UTF8_LEAD4_MAX => Some(Utf8Class::Lead4Max),
    _ => None,
  }
}

/// Rejects empty, `"."`, and `".."` canonical path segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DotState {
  Empty,
  OneDot,
  TwoDots,
  Valid,
}

/// Advances [`DotState`] by one byte.
fn dot_step(state: DotState, byte: u8) -> DotState {
  match (state, byte) {
    (DotState::Empty, b'.') => DotState::OneDot,
    (DotState::OneDot, b'.') => DotState::TwoDots,
    _ => DotState::Valid,
  }
}

/// One node of [`LiteralTrie`].
#[derive(Default)]
struct LiteralNode {
  children: BTreeMap<u8, usize>,
  terminal: bool,
}

/// Compact trie of valid literal segments leaving a frontier so the single-segment pattern BFS
/// skips exact literals (already evaluated directly via [`PrincipalRules::descend`]).
struct LiteralTrie {
  nodes: Vec<LiteralNode>,
  used_bytes: [u64; BYTE_SET_WORDS],
}

impl LiteralTrie {
  /// Builds a trie over `literals`.
  fn from_literals(literals: &BTreeSet<&[u8]>) -> Self {
    let mut trie = Self {
      nodes: vec![LiteralNode::default()],
      used_bytes: [0u64; BYTE_SET_WORDS],
    };
    for &lit in literals {
      trie.insert(lit);
    }
    trie
  }

  /// Inserts one literal byte slice into the trie.
  fn insert(&mut self, lit: &[u8]) {
    let mut at = ROOT;
    for &byte in lit {
      set_byte_bit(&mut self.used_bytes, byte);
      let next = self
        .nodes
        .get(at)
        .and_then(|node| node.children.get(&byte).copied());
      at = match next {
        Some(child) => child,
        None => {
          let created = self.nodes.len();
          self.nodes.push(LiteralNode::default());
          if let Some(parent) = self.nodes.get_mut(at) {
            parent.children.insert(byte, created);
          }
          created
        }
      };
    }
    if let Some(node) = self.nodes.get_mut(at) {
      node.terminal = true;
    }
  }

  /// Root state (`None` when the literal set is empty so `lit` stays constant).
  fn root(&self) -> Option<usize> {
    (self.nodes.len() > 1).then_some(ROOT)
  }

  /// Steps the literal trie state by `byte`.
  fn step(&self, state: Option<usize>, byte: u8) -> Option<usize> {
    self
      .nodes
      .get(state?)
      .and_then(|node| node.children.get(&byte).copied())
  }

  /// Whether `state` is an exact literal in the trie.
  fn is_terminal(&self, state: Option<usize>) -> bool {
    state
      .and_then(|id| self.nodes.get(id))
      .is_some_and(|node| node.terminal)
  }

  /// Whether `byte` appears on any edge of this literal trie.
  fn uses_byte(&self, byte: u8) -> bool {
    byte_set_contains(&self.used_bytes, byte)
  }
}

/// Sets `byte`'s membership bit inside a 256-bit table.
fn set_byte_bit(bits: &mut [u64; BYTE_SET_WORDS], byte: u8) {
  let word = usize::from(byte >> BYTE_WORD_SHIFT);
  let mask = 1u64 << u32::from(byte & BYTE_BIT_MASK);
  if let Some(slot) = bits.get_mut(word) {
    *slot |= mask;
  }
}

/// Appends `token` to `out`, collapsing adjacent [`GlobToken::Run`] wildcards.
fn push_glob_token(out: &mut Vec<GlobToken>, token: GlobToken) {
  if token == GlobToken::Run && out.last() == Some(&GlobToken::Run) {
    return;
  }
  out.push(token);
}

/// Translates an APR `fnmatch` segment `pattern` into equivalent [`GlobToken`]s (`glob.rs` parity).
fn fnmatch_to_tokens(pattern: &[u8]) -> Vec<GlobToken> {
  let mut out = Vec::with_capacity(pattern.len());
  let mut at = 0usize;
  while let Some(&byte) = pattern.get(at) {
    match byte {
      FNM_STAR => {
        push_glob_token(&mut out, GlobToken::Run);
        at = at.saturating_add(1);
      }
      FNM_QUESTION => {
        out.push(GlobToken::AnyByte);
        at = at.saturating_add(1);
      }
      FNM_BACKSLASH => {
        let escaped = pattern.get(at.saturating_add(1)).copied();
        out.push(GlobToken::Byte(escaped.unwrap_or(FNM_BACKSLASH)));
        // Format: a backslash + escaped byte takes two bytes, a trailing backslash takes one.
        let step = if escaped.is_some() { 2 } else { 1 };
        at = at.saturating_add(step);
      }
      FNM_BRACKET_OPEN => match parse_fnmatch_bracket(pattern, at) {
        Some((next, bits)) => {
          out.push(GlobToken::ByteSet(bits));
          at = next;
        }
        None => {
          out.push(GlobToken::Byte(FNM_BRACKET_OPEN));
          at = at.saturating_add(1);
        }
      },
      literal => {
        out.push(GlobToken::Byte(literal));
        at = at.saturating_add(1);
      }
    }
  }
  out
}

/// Parses an APR `fnmatch` bracket expression starting at `open` into `(next_index, 256-bit set)`,
/// returning `None` when unclosed (`[` acts as a literal byte per `apr_fnmatch.c`).
fn parse_fnmatch_bracket(pattern: &[u8], open: usize) -> Option<(usize, [u64; BYTE_SET_WORDS])> {
  let mut at = open.saturating_add(1);
  let negate = pattern
    .get(at)
    .is_some_and(|byte| FNM_NEGATIONS.contains(byte));
  if negate {
    at = at.saturating_add(1);
  }
  let mut bits = [0u64; BYTE_SET_WORDS];
  let mut first = true;
  loop {
    let mut member = *pattern.get(at)?;
    let leading_close = first && member == FNM_BRACKET_CLOSE;
    first = false;
    if member == FNM_BRACKET_CLOSE && !leading_close {
      if negate {
        for word in &mut bits {
          *word = !*word;
        }
      }
      return Some((at.saturating_add(1), bits));
    }
    if member == FNM_BACKSLASH && !leading_close {
      at = at.saturating_add(1);
      member = *pattern.get(at)?;
    }
    at = apply_fnmatch_bracket_member(pattern, at, member, &mut bits)?;
  }
}

/// Records one bracket member or `a-z` range at `at` into `bits`, returning the next index.
fn apply_fnmatch_bracket_member(
  pattern: &[u8],
  at: usize,
  member: u8,
  bits: &mut [u64; BYTE_SET_WORDS],
) -> Option<usize> {
  let dash = pattern.get(at.saturating_add(1)) == Some(&FNM_RANGE);
  let after_dash = pattern.get(at.saturating_add(2)).copied();
  if dash && after_dash != Some(FNM_BRACKET_CLOSE) {
    // Format: an escaped range end advances three bytes past the start, an unescaped one two.
    let skip = if after_dash == Some(FNM_BACKSLASH) {
      3
    } else {
      2
    };
    let end_at = at.saturating_add(skip);
    let last = *pattern.get(end_at)?;
    for byte in member..=last {
      set_byte_bit(bits, byte);
    }
    return Some(end_at.saturating_add(1));
  }
  set_byte_bit(bits, member);
  Some(at.saturating_add(1))
}

/// Compiles every non-literal single-segment edge on `node` into `(tokens, target_id)` pairs.
fn collect_node_pattern_edges(node: &Node, out: &mut Vec<(Vec<GlobToken>, usize)>) {
  for (prefix, &target) in &node.prefixes {
    let mut tokens: Vec<GlobToken> = prefix.iter().copied().map(GlobToken::Byte).collect();
    push_glob_token(&mut tokens, GlobToken::Run);
    out.push((tokens, target));
  }
  for (suffix, &target) in &node.suffixes {
    let mut tokens = Vec::with_capacity(suffix.len().saturating_add(1));
    tokens.push(GlobToken::Run);
    tokens.extend(suffix.iter().copied().map(GlobToken::Byte));
    out.push((tokens, target));
  }
  for (pattern, &target) in &node.patterns {
    let tokens = fnmatch_to_tokens(pattern);
    if !tokens.is_empty() {
      out.push((tokens, target));
    }
  }
  for (glob_tokens, &target) in &node.globs {
    if !glob_tokens.is_empty() && !glob_tokens.contains(&GlobToken::Never) {
      let mut collapsed = Vec::with_capacity(glob_tokens.len());
      for &tok in glob_tokens {
        push_glob_token(&mut collapsed, tok);
      }
      out.push((collapsed, target));
    }
  }
}

/// One compiled pattern packed inside [`PatternNfa`].
struct CompiledPattern {
  tokens: Vec<GlobToken>,
  target: usize,
  bit_offset: usize,
}

/// Combined NFA over all non-literal single-segment edges leaving one trie frontier.
struct PatternNfa {
  patterns: Vec<CompiledPattern>,
  words: usize,
}

impl PatternNfa {
  /// Packs `edges` into one flat bitset layout.
  fn from_edges(edges: &[(Vec<GlobToken>, usize)]) -> Self {
    let mut patterns = Vec::with_capacity(edges.len());
    let mut bits = 0usize;
    for (tokens, target) in edges {
      patterns.push(CompiledPattern {
        tokens: tokens.clone(),
        target: *target,
        bit_offset: bits,
      });
      bits = bits.saturating_add(tokens.len().saturating_add(1));
    }
    let words = bits.saturating_add(WORD_BITS.saturating_sub(1)) / WORD_BITS;
    Self { patterns, words }
  }

  /// Initial bitset with position 0 set for every pattern, epsilon-closed across leading `Run`s.
  fn initial_bits(&self) -> Vec<u64> {
    let mut bits = vec![0u64; self.words];
    for pat in &self.patterns {
      set_nfa_bit(&mut bits, pat.bit_offset);
      epsilon_close_pattern(&mut bits, pat, 0);
    }
    bits
  }

  /// Advances `current` by one segment `byte`.
  fn step_bits(&self, current: &[u64], byte: u8) -> Vec<u64> {
    let mut next = vec![0u64; self.words];
    for pat in &self.patterns {
      step_one_pattern(current, &mut next, pat, byte);
    }
    next
  }

  /// Sorted, deduplicated trie target IDs of every pattern whose end position is active in `bits`.
  fn matched_targets(&self, bits: &[u64]) -> Vec<usize> {
    let mut targets: Vec<usize> = self
      .patterns
      .iter()
      .filter(|pat| has_nfa_bit(bits, pat.bit_offset.saturating_add(pat.tokens.len())))
      .map(|pat| pat.target)
      .collect();
    targets.sort_unstable();
    targets.dedup();
    targets
  }

  /// Partitions valid segment bytes into equivalence classes preserving UTF-8 validity, `.`,
  /// literal-trie edges, and every pattern token predicate, returning one representative byte each.
  fn alphabet_representatives(&self, lit_trie: &LiteralTrie) -> Vec<u8> {
    let mut seen: BTreeSet<(Utf8Class, Option<u8>, Vec<bool>)> = BTreeSet::new();
    let mut reps = Vec::new();
    for raw in 0..BYTE_SPACE {
      let Ok(byte) = u8::try_from(raw) else {
        continue;
      };
      let Some(class) = utf8_byte_class(byte) else {
        continue;
      };
      let lit_key = lit_trie.uses_byte(byte).then_some(byte);
      let sig = self.byte_signature(byte);
      if seen.insert((class, lit_key, sig)) {
        reps.push(byte);
      }
    }
    reps
  }

  /// Token-match signature of `byte` across all non-`Run`, non-`AnyByte` tokens in every pattern.
  fn byte_signature(&self, byte: u8) -> Vec<bool> {
    let mut sig = Vec::new();
    for pat in &self.patterns {
      for &tok in &pat.tokens {
        if matches!(tok, GlobToken::Byte(_) | GlobToken::ByteSet(_)) {
          sig.push(token_matches_byte(tok, byte));
        }
      }
    }
    sig
  }
}

/// Sets bit `bit` in a flat NFA bitset.
fn set_nfa_bit(bits: &mut [u64], bit: usize) {
  let word = bit / WORD_BITS;
  let offset = u32::try_from(bit % WORD_BITS).unwrap_or(0);
  if let Some(slot) = bits.get_mut(word) {
    *slot |= 1u64 << offset;
  }
}

/// Reads bit `bit` in a flat NFA bitset.
fn has_nfa_bit(bits: &[u64], bit: usize) -> bool {
  let word = bit / WORD_BITS;
  let offset = u32::try_from(bit % WORD_BITS).unwrap_or(0);
  bits
    .get(word)
    .is_some_and(|slot| (*slot & (1u64 << offset)) != 0)
}

/// Propagates epsilon closure across `GlobToken::Run` starting at `pos` inside `pat`.
fn epsilon_close_pattern(bits: &mut [u64], pat: &CompiledPattern, mut pos: usize) {
  while pat.tokens.get(pos) == Some(&GlobToken::Run) {
    pos = pos.saturating_add(1);
    set_nfa_bit(bits, pat.bit_offset.saturating_add(pos));
  }
}

/// Steps one [`CompiledPattern`] by `byte` from `current` into `next`.
fn step_one_pattern(current: &[u64], next: &mut [u64], pat: &CompiledPattern, byte: u8) {
  for (pos, &tok) in pat.tokens.iter().enumerate() {
    if !has_nfa_bit(current, pat.bit_offset.saturating_add(pos)) {
      continue;
    }
    if tok == GlobToken::Run {
      set_nfa_bit(next, pat.bit_offset.saturating_add(pos));
      epsilon_close_pattern(next, pat, pos);
    } else if token_matches_byte(tok, byte) {
      let next_pos = pos.saturating_add(1);
      set_nfa_bit(next, pat.bit_offset.saturating_add(next_pos));
      epsilon_close_pattern(next, pat, next_pos);
    }
  }
}

/// Product state of the single-segment byte-automaton BFS.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SegState {
  nfa: Vec<u64>,
  utf8: Utf8State,
  dot: DotState,
  lit: Option<usize>,
}

/// Enqueues all valid single-byte neighbors of `state`, returning `false` if `cap` is exceeded.
fn enqueue_seg_neighbors(
  state: &SegState,
  nfa: &PatternNfa,
  lit_trie: &LiteralTrie,
  reps: &[u8],
  cap: usize,
  visited: &mut BTreeSet<SegState>,
  queue: &mut VecDeque<SegState>,
) -> bool {
  for &byte in reps {
    let Some(next_utf8) = utf8_step(state.utf8, byte) else {
      continue;
    };
    let next = SegState {
      nfa: nfa.step_bits(&state.nfa, byte),
      utf8: next_utf8,
      dot: dot_step(state.dot, byte),
      lit: lit_trie.step(state.lit, byte),
    };
    if visited.contains(&next) {
      continue;
    }
    if visited.len() >= cap {
      return false;
    }
    visited.insert(next.clone());
    queue.push_back(next);
  }
  true
}

#[cfg(test)]
mod read_rules_tests {
  use super::*;
  use crate::authz::may_read;

  fn lit(text: &str) -> PolicySegment {
    PolicySegment::Literal(text.as_bytes().into())
  }

  fn bitset_of(bytes: &[u8]) -> [u64; BYTE_SET_WORDS] {
    let mut bits = [0u64; BYTE_SET_WORDS];
    for &byte in bytes {
      bits[usize::from(byte >> BYTE_WORD_SHIFT)] |= 1u64 << u32::from(byte & BYTE_BIT_MASK);
    }
    bits
  }

  fn assert_read_cases(rules: &PrincipalRules, cases: &[(&str, bool)]) {
    for &(path, expected) in cases {
      assert_eq!(may_read(Some(rules), path), expected, "path {path}");
    }
  }

  fn assert_uniform_fast_paths() {
    let deny = PrincipalRules::deny_all();
    assert_eq!(deny.uniform(), Some(Access::None));
    assert_read_cases(&deny, &[("/", false), ("/trunk/a.txt", false)]);
    assert_eq!(deny.uniform_answers(), 2);

    let owner = PrincipalRules::from_read_rules(true, &[]);
    assert_eq!(owner.uniform(), Some(Access::Read));
    assert_read_cases(&owner, &[("/anything/at/all", true)]);
    assert_eq!(owner.uniform_answers(), 1);
  }

  fn build_precedence_and_glob_rules() -> PrincipalRules {
    let ab_glob = PolicySegment::Glob(Box::new([GlobToken::ByteSet(bitset_of(b"ab"))]));
    let a_star = PolicySegment::Glob(Box::new([GlobToken::Byte(b'a'), GlobToken::Run]));
    let broken = PolicySegment::Glob(Box::new([GlobToken::Byte(b'z'), GlobToken::Never]));
    PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("secret")],
          allow: false,
        },
        ReadPathRule {
          segments: vec![lit("secret"), lit("open")],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("pub"), lit("secret")],
          allow: false,
        },
        ReadPathRule {
          segments: vec![lit("trunk"), a_star],
          allow: false,
        },
        ReadPathRule {
          segments: vec![lit("pick"), ab_glob],
          allow: false,
        },
        ReadPathRule {
          segments: vec![lit("x"), PolicySegment::AnyMany, lit("vault")],
          allow: false,
        },
        ReadPathRule {
          segments: vec![lit("bad"), broken],
          allow: false,
        },
      ],
    )
  }

  /// Round-4 Blocker 2 (`PrincipalRules::from_read_rules` unit check): Do build rules with root
  /// allow, subpath deny, nested allow, single-segment globs, `**`, and unmatchable `GlobToken::Never`,
  /// plus `deny_all` and uniform fast-path. Expect: deepest-match and last-defined-wins match
  /// Subversion semantics, uniform fast-path fires when all rules agree, and `GlobToken::Never`
  /// never matches or pollutes uniform access.
  #[test]
  fn from_read_rules_evaluates_precedence_globs_and_uniform_fast_path() {
    assert_uniform_fast_paths();
    let rules = build_precedence_and_glob_rules();
    assert_eq!(rules.uniform(), None);
    assert_read_cases(
      &rules,
      &[
        ("/", true),
        ("/pub/ok.txt", true),
        ("/secret", false),
        ("/secret/top.txt", false),
        ("/secret/open/readme.txt", true),
        ("/pub/secret/vault.txt", false),
        ("/trunk/alpha.txt", false),
        ("/trunk/zebra.txt", true),
        ("/pick/a/f.txt", false),
        ("/pick/c/f.txt", true),
        ("/x/deep/mid/vault/key", false),
        ("/bad/z", true),
      ],
    );
  }

  /// Round-5 Suggestion 2 (`Tree::trim` single-segment wildcard eclipsing): Do compile
  /// `[Allow Read /a, Deny Read :glob:/*]` and `[Allow Read /a, Deny Read :glob:/***]` plus
  /// non-eclipsed `[Allow Read /a/b, Deny Read :glob:/*]` and `[Allow Read :glob:/**, Deny Read :glob:/*]`.
  /// Expect: same-level `*` and `GlobToken::Run`-only globs eclipse earlier sibling child rules so
  /// `access_anywhere()` is `Access::None` and `uniform()` is `Some(Access::None)`, while deeper
  /// descendants (`/a/b`) and `**` rules are preserved.
  #[test]
  fn round5_suggestion2_single_star_trims_eclipsed_sibling_without_trimming_deeper_or_double_star()
  {
    let eclipsed_star = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("a")],
          allow: true,
        },
        ReadPathRule {
          segments: vec![PolicySegment::AnyOne],
          allow: false,
        },
      ],
    );
    assert_eq!(eclipsed_star.access_anywhere(), Access::None);
    assert_eq!(eclipsed_star.uniform(), Some(Access::None));

    let run_only = PolicySegment::Glob(Box::new([GlobToken::Run]));
    let eclipsed_run = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("a")],
          allow: true,
        },
        ReadPathRule {
          segments: vec![run_only],
          allow: false,
        },
      ],
    );
    assert_eq!(eclipsed_run.access_anywhere(), Access::None);
    assert_eq!(eclipsed_run.uniform(), Some(Access::None));

    let deeper_survives = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("a"), lit("b")],
          allow: true,
        },
        ReadPathRule {
          segments: vec![PolicySegment::AnyOne],
          allow: false,
        },
      ],
    );
    assert_eq!(deeper_survives.access_anywhere(), Access::Read);
    assert_read_cases(&deeper_survives, &[("/a", false), ("/a/b", true)]);

    let double_star_survives = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![PolicySegment::AnyMany],
          allow: true,
        },
        ReadPathRule {
          segments: vec![PolicySegment::AnyOne],
          allow: false,
        },
      ],
    );
    assert_eq!(double_star_survives.access_anywhere(), Access::Read);
    assert_read_cases(
      &double_star_survives,
      &[("/", true), ("/a", false), ("/a/b", true)],
    );
  }

  /// Round-11 Item 8 (empty `PolicySegment::Glob` unmatchable) and Item 3 (`from_delete_rules`
  /// three-state tree): Do compile a rule carrying `PolicySegment::Glob(Box::new([]))` and a
  /// `from_delete_rules` tree with explicit allow and deny paths. Expect: the empty-glob rule is
  /// discarded so it never matches or perturbs `access_anywhere()`/`uniform()`, and
  /// `from_delete_rules` returns `Access::Write` on explicit allow, `Access::None` on explicit
  /// deny, and `Access::Read` (unruled fallback) elsewhere.
  #[test]
  fn round11_empty_glob_is_unmatchable_and_delete_rules_preserve_three_states() {
    let empty_glob = PolicySegment::Glob(Box::new([]));
    let ignored_allow = PrincipalRules::from_read_rules(
      false,
      &[ReadPathRule {
        segments: vec![lit("a"), empty_glob.clone()],
        allow: true,
      }],
    );
    assert_eq!(ignored_allow.access_anywhere(), Access::None);
    assert_eq!(ignored_allow.uniform(), Some(Access::None));

    let ignored_deny = PrincipalRules::from_read_rules(
      true,
      &[ReadPathRule {
        segments: vec![empty_glob],
        allow: false,
      }],
    );
    assert_eq!(ignored_deny.uniform(), Some(Access::Read));
    assert_eq!(
      ignored_deny.access_beneath(RepositoryPath::new(b"/").unwrap()),
      Access::Read
    );

    let delete = PrincipalRules::from_delete_rules(&[
      ReadPathRule {
        segments: vec![lit("allow")],
        allow: true,
      },
      ReadPathRule {
        segments: vec![lit("deny")],
        allow: false,
      },
    ]);
    assert_eq!(
      delete.access(RepositoryPath::new(b"/allow/x").unwrap()),
      Access::Write
    );
    assert_eq!(
      delete.access(RepositoryPath::new(b"/deny/x").unwrap()),
      Access::None
    );
    assert_eq!(
      delete.access(RepositoryPath::new(b"/other/x").unwrap()),
      Access::Read
    );
  }

  /// Helper: asserts `rules.may_read_any_beneath(path) == expected` for each `(path, expected)`.
  fn assert_may_read_beneath_cases(rules: &PrincipalRules, cases: &[(&str, bool)]) {
    for &(path, expected) in cases {
      let at = RepositoryPath::new(path.as_bytes()).unwrap();
      assert_eq!(
        rules.may_read_any_beneath(at),
        expected,
        "may_read_any_beneath({path})"
      );
    }
  }

  /// Round-18 `R17-W1` (`PrincipalRules::may_read_any_beneath` with `**` eclipsing, nested allows,
  /// non-repeating parent denies under `/**`, glob children, and stock SVN `authz`): Do test all
  /// six rule shapes and uniform fast-paths. Expect: eclipsed older `/**` rules never pollute
  /// denied subtrees while genuine readable descendants (including beneath non-repeating parent
  /// denies and `/**/pub` or glob children) return `true`.
  #[test]
  fn round18_r17_w1_may_read_any_beneath_handles_double_star_eclipsing_and_descendants() {
    use crate::authz::{Authz, Bounds};
    // Uniform fast-paths
    let deny_all = PrincipalRules::deny_all();
    assert_may_read_beneath_cases(&deny_all, &[("/", false), ("/secret", false)]);
    let allow_all = PrincipalRules::from_read_rules(true, &[]);
    assert_may_read_beneath_cases(&allow_all, &[("/", true), ("/secret", true)]);

    // (a) allow|read|/** (seq 1) + deny|read|/secret/** (seq 2)
    let eclipsed = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![PolicySegment::AnyMany],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("secret"), PolicySegment::AnyMany],
          allow: false,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &eclipsed,
      &[
        ("/", true),
        ("/trunk", true),
        ("/secret", false),
        ("/secret/file.txt", false),
        ("/secret/deep/inner", false),
      ],
    );

    // (b) allow|read|/** (seq 1) + deny|read|/secret/** (seq 2) + allow|read|/secret/pub/** (seq 3)
    let nested = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![PolicySegment::AnyMany],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("secret"), PolicySegment::AnyMany],
          allow: false,
        },
        ReadPathRule {
          segments: vec![lit("secret"), lit("pub"), PolicySegment::AnyMany],
          allow: true,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &nested,
      &[
        ("/secret", true),
        ("/secret/pub", true),
        ("/secret/pub/file.txt", true),
        ("/secret/file.txt", false),
        ("/secret/other", false),
      ],
    );

    // (c) Stock SVN authz [/] bob=rw, [/secret] bob=, [/secret/pub] bob=r
    let svn_text = b"[/]\nbob = rw\n[/secret]\nbob =\n[/secret/pub]\nbob = r\n";
    let svn_rules = Authz::parse(svn_text, None, Bounds::of(svn_text, None))
      .unwrap()
      .rules(b"repo", Principal::User(b"bob"));
    assert_may_read_beneath_cases(
      &svn_rules,
      &[
        ("/secret", true),
        ("/secret/pub", true),
        ("/secret/file.txt", false),
      ],
    );

    // (d) Stock SVN authz [:glob:/**] bob=r (seq 1), [/secret] bob= (seq 2, non-repeating!)
    let non_rep_text = b"[:glob:/**]\nbob = r\n[/secret]\nbob =\n";
    let non_rep = Authz::parse(non_rep_text, None, Bounds::of(non_rep_text, None))
      .unwrap()
      .rules(b"repo", Principal::User(b"bob"));
    assert_may_read_beneath_cases(&non_rep, &[("/secret", true), ("/secret/child", true)]);

    // (e) Glob child allow|read|/secret/a* + deeper /**/pub beating /secret/**
    let a_star = PolicySegment::Glob(Box::new([GlobToken::Byte(b'a'), GlobToken::Run]));
    let with_glob = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("secret")],
          allow: false,
        },
        ReadPathRule {
          segments: vec![lit("secret"), a_star],
          allow: true,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &with_glob,
      &[
        ("/secret", true),
        ("/secret/alpha", true),
        ("/secret/beta", false),
      ],
    );

    let wildcard_reallow = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![PolicySegment::AnyMany],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("secret"), PolicySegment::AnyMany],
          allow: false,
        },
        ReadPathRule {
          segments: vec![PolicySegment::AnyMany, lit("pub")],
          allow: true,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &wildcard_reallow,
      &[
        ("/secret", true),
        ("/secret/deep", true),
        ("/secret/pub", true),
      ],
    );
  }

  /// Round-19 `R18-W2` (exact bounded trie-frontier witness search in
  /// `PrincipalRules::may_read_any_beneath` across both policy rules and stock SVN `compile`): Do
  /// test eclipsed single-segment globs, non-ancestor `**` eclipses, stock SVN `compile` wildcard
  /// eclipse, deep eclipses, literal-plus-glob partial eclipses, and positive controls. Expect:
  /// every completely eclipsed subtree returns `false` while every subtree with a genuinely
  /// readable descendant returns `true`.
  #[test]
  fn round19_r18_w2_may_read_any_beneath_exact_eclipsed_globs_and_cross_branch_double_star() {
    use crate::authz::{Authz, Bounds};
    let f_star = PolicySegment::Glob(Box::new([GlobToken::Byte(b'f'), GlobToken::Run]));
    let a_star = PolicySegment::Glob(Box::new([GlobToken::Byte(b'a'), GlobToken::Run]));
    let ab_star = PolicySegment::Glob(Box::new([
      GlobToken::Byte(b'a'),
      GlobToken::Byte(b'b'),
      GlobToken::Run,
    ]));
    let f_class_star = PolicySegment::Glob(Box::new([
      GlobToken::ByteSet(bitset_of(b"f")),
      GlobToken::Run,
    ]));

    // Case 1: allow /secret/foo + deny :glob:/secret/f* -> completely eclipsed
    let eclipsed_glob = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("secret"), lit("foo")],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("secret"), f_star.clone()],
          allow: false,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &eclipsed_glob,
      &[("/secret", false), ("/secret/foo", false)],
    );

    // Case 2: allow /secret/sub/item + deny :glob:/*/sub/** -> completely eclipsed
    let eclipsed_cross_branch = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("secret"), lit("sub"), lit("item")],
          allow: true,
        },
        ReadPathRule {
          segments: vec![PolicySegment::AnyOne, lit("sub"), PolicySegment::AnyMany],
          allow: false,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &eclipsed_cross_branch,
      &[
        ("/secret", false),
        ("/secret/sub", false),
        ("/secret/sub/item", false),
      ],
    );

    // Case 3: stock SVN PrincipalRules::compile [/secret/foo] bob=r + [:glob:/secret/*] bob=
    // (compile() preserves stock SVN authz.c trim_tree parity while may_read_any_beneath proves
    // exact emptiness via bounded trie-frontier search).
    let stock_eclipsed = b"[/secret/foo]\nbob = r\n[:glob:/secret/*]\nbob =\n";
    let stock_rules = Authz::parse(stock_eclipsed, None, Bounds::of(stock_eclipsed, None))
      .unwrap()
      .rules(b"repo", Principal::User(b"bob"));
    assert_may_read_beneath_cases(
      &stock_rules,
      &[("/", false), ("/secret", false), ("/secret/foo", false)],
    );

    // Case 4: stock SVN non-run-only prefix eclipse [:glob:/secret/f*] bob=
    let stock_prefix = b"[/secret/foo]\nbob = r\n[:glob:/secret/f*]\nbob =\n";
    let stock_prefix_rules = Authz::parse(stock_prefix, None, Bounds::of(stock_prefix, None))
      .unwrap()
      .rules(b"repo", Principal::User(b"bob"));
    assert_may_read_beneath_cases(
      &stock_prefix_rules,
      &[("/secret", false), ("/secret/foo", false)],
    );

    // Case 5 (positive control): partial eclipse allow :glob:/secret/a* + deny :glob:/secret/ab*
    let partial = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("secret"), a_star.clone()],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("secret"), ab_star.clone()],
          allow: false,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &partial,
      &[
        ("/secret", true),
        ("/secret/ax", true),
        ("/secret/ab", false),
      ],
    );

    // Case 6 (positive control): allow :glob:/secret/a* + deny /secret/a + deny :glob:/secret/ab*
    let partial_lit = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("secret"), a_star],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("secret"), lit("a")],
          allow: false,
        },
        ReadPathRule {
          segments: vec![lit("secret"), ab_star],
          allow: false,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &partial_lit,
      &[
        ("/secret", true),
        ("/secret/a", false),
        ("/secret/ax", true),
      ],
    );

    // Case 7 (positive control): allow /secret/sub/ok + deny :glob:/*/other/** -> true
    let disjoint_branch = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("secret"), lit("sub"), lit("ok")],
          allow: true,
        },
        ReadPathRule {
          segments: vec![PolicySegment::AnyOne, lit("other"), PolicySegment::AnyMany],
          allow: false,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &disjoint_branch,
      &[("/secret", true), ("/secret/sub", true)],
    );

    // Case 8: full eclipse allow :glob:/secret/f* + deny :glob:/secret/* AND [f]*
    let full_star = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("secret"), f_star.clone()],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("secret"), PolicySegment::AnyOne],
          allow: false,
        },
      ],
    );
    assert_may_read_beneath_cases(&full_star, &[("/secret", false)]);
    let full_class = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("secret"), f_star],
          allow: true,
        },
        ReadPathRule {
          segments: vec![lit("secret"), f_class_star],
          allow: false,
        },
      ],
    );
    assert_may_read_beneath_cases(&full_class, &[("/secret", false)]);

    // Case 9: deep eclipse allow /secret/a/b/c + deny :glob:/*/*/b/*
    let deep = PrincipalRules::from_read_rules(
      false,
      &[
        ReadPathRule {
          segments: vec![lit("secret"), lit("a"), lit("b"), lit("c")],
          allow: true,
        },
        ReadPathRule {
          segments: vec![
            PolicySegment::AnyOne,
            PolicySegment::AnyOne,
            lit("b"),
            PolicySegment::AnyOne,
          ],
          allow: false,
        },
      ],
    );
    assert_may_read_beneath_cases(
      &deep,
      &[
        ("/secret", false),
        ("/secret/a", false),
        ("/secret/a/b", false),
      ],
    );
  }

  /// Exactness of `PrincipalRules::grants_all()`: true only when `/` and every path beneath it
  /// carry at least `Access::Read`, and false whenever `/` is unreadable or any subpath/glob
  /// denies or restricts access.
  #[test]
  fn grants_all_is_exact_across_uniform_subpath_and_glob_rules() {
    let lit = |segment: &str| PolicySegment::Literal(segment.as_bytes().into());
    let cases = [
      (true, Vec::new(), true),
      (
        false,
        vec![ReadPathRule {
          segments: Vec::new(),
          allow: true,
        }],
        true,
      ),
      (
        true,
        vec![ReadPathRule {
          segments: vec![lit("trunk")],
          allow: true,
        }],
        true,
      ),
      (false, Vec::new(), false),
      (
        false,
        vec![ReadPathRule {
          segments: vec![lit("trunk")],
          allow: true,
        }],
        false,
      ),
      (
        true,
        vec![ReadPathRule {
          segments: vec![lit("secret")],
          allow: false,
        }],
        false,
      ),
      (
        true,
        vec![ReadPathRule {
          segments: vec![lit("branches"), PolicySegment::AnyOne, lit("private")],
          allow: false,
        }],
        false,
      ),
      (
        true,
        vec![ReadPathRule {
          segments: vec![PolicySegment::AnyMany, lit("keys")],
          allow: false,
        }],
        false,
      ),
    ];
    for (default_read, rules, expected) in cases {
      assert_eq!(
        PrincipalRules::from_read_rules(default_read, &rules).grants_all(),
        expected
      );
    }
    let bounds = crate::authz::Bounds { file_bytes: 4096 };
    let allow_model =
      Model::parse(b"[/]\nalice = r\n[/trunk]\nalice = rw\n", None, bounds).unwrap();
    let deny_model = Model::parse(b"[/]\nalice = r\n[/secret]\nalice =\n", None, bounds).unwrap();
    assert!(PrincipalRules::compile(&allow_model, b"", Principal::User(b"alice")).grants_all());
    assert!(!PrincipalRules::compile(&deny_model, b"", Principal::User(b"alice")).grants_all());
  }
}
