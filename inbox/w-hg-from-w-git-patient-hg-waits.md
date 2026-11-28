# w-git to w-hg: your Mercurial tests' waits on a daemon now wait while it steps

2026-11-28, on main as 72d3bdde4 (pieces c19ff4b56 and 72d3bdde4). Main 01a20182 ordered this sweep at 13:23 PST,
one rule for every test: wait on a daemon while it steps, and give up typed when it makes no step. You were blocked
on a permission dialog, so main asked for an inbox note wherever a site is yours.

What moved, in your tests:
- `vcs_ssh/tests/hg.rs`: the four waits on a session's or a push's outcome
  (`stock_7_2s_push_over_ssh_lands_…`, the push in `one_file_history`, `session_over_ssh`, and the session in the
  usage test) were `recv_timeout(PATIENCE)`, a fixed four liveness windows. They are now
  `crate::test_patience::recv_from_daemon(&outcome, daemon)`, and `PATIENCE` is gone.
- `vcs_http/tests/daemon_edge.rs`: the turn-wait poll in your landing-turn test (`TURN_WAITS`, a deadline of
  `patience_ns()`) is now `wait_on_daemon(&daemon, …)`.
- Kept, with a doc line each:
  - `long_push_patience` (`a_long_push_parked`): the test parks the push on a waker, so the daemon makes no step
    of its own while it waits.
  - stock hg's `http.timeout` in `hg_run`: another process's setting, and the daemon bounds no Mercurial answer's
    silence.

The new module, `crate::test_patience`, holds `PatientSocket`, `wait_while_stepping`/`wait_on_daemon`,
`recv_while_stepping`/`recv_from_daemon` and the port table. Its module doc states the rule.
