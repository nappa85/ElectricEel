// Phone-key lifecycle of the Rust core: `Core` (core.rs), `ProtocolClient`
// (protocol_client.rs) and the two runtime loops (runtime.rs). See
// docs/verification.md. The decision rules restate helper/src/lifecycle.rs,
// and core/replay_tests.rs replays this model's traces (generate-traces.sh)
// against the code: change one, and the replay tells whether the other
// still agrees.
//
// One step is one atomic piece of a thread's or a task's work. The BLE
// executor's steps are what it does while holding `phone_key_gate`; where it
// releases the gate mid-operation (maintain -> start, resume -> start,
// pairing around the NFC wait) the operation is split, so the others
// interleave there. The others are the control loop task (drains presence
// events, reports app resume), the presence controller task, the Go library
// (sessions fail at any time) and the GUI thread (shutdown).
//
// Abstracted away: timing (a retry deadline is either due or not), the
// keepalive lease task (it only reads `enabled`), events other than
// `Stopped`, the vault (keys are always readable), and the pending-address
// machinery.
module phone_key_lifecycle {
  // A Go session in the client's slot. id 0: the slot is empty.
  type Session = { id: int, vin: str, key: int, alive: bool }

  type State = {
    // config.json and the key in memory (`Core::cfg`, `Core::key`).
    // vin "none": unset; key 0: no key.
    cfgVin: str,
    cfgPaired: bool,
    cfgKey: int,
    // `Core`
    enabled: bool,        // phone_key_enabled
    started: bool,        // phone_key_started
    retryPending: bool,   // phone_key_retry_at.is_some()
    // `ProtocolClient`
    gen: int,             // generation
    mode: bool,
    cancelled: bool,
    slot: Session,
    nextId: int,
    // `connected`: a link up, a command's here (presence connects only on
    // an advertisement, which the model leaves out). Up only on a session
    // that runs (`is_connected`: `linkedUp`).
    linked: bool,
    terminal: int,        // terminal Stopped event's generation, 0: none
    // The presence controller task and the session it holds.
    ctrlRunning: bool,
    ctrlGen: int,
    ctrlSid: int,
    // Runtime
    stoppedCounter: int,  // `stopped` AtomicU64
    resumeFlag: bool,
    shutdown: bool,
    // The BLE executor: "boot", "top" (resume/maintain), "wait" (next
    // request), "maintainStart", "resumeStart", "pairNfc", "done".
    pc: str,
    pairVin: str,
    pairKey: int,
    // Set when `maintain_phone_key` retires presence that was working.
    staleRetire: bool,
  }

  pure val NoSession: Session = { id: 0, vin: "none", key: 0, alive: false }
  pure val Vins = Set("none", "A", "B")

  var st: State

  // ---------------------------------------------------------------- views

  pure def eligible(s: State): bool =
    s.cfgVin != "none" and s.cfgPaired and s.cfgKey != 0

  // `ProtocolClient::is_presence_active`
  pure def presenceActive(s: State): bool =
    s.mode and s.slot.id != 0 and s.slot.alive

  // The controller's session is the one in the slot, still alive.
  pure def ctrlSessionAlive(s: State): bool =
    s.ctrlSid == s.slot.id and s.slot.alive

  // Presence really works: a controller watches a live session.
  pure def working(s: State): bool =
    s.ctrlRunning and s.mode and ctrlSessionAlive(s)

  // ------------------------------------------------- ProtocolClient pieces

  // `emit(Stopped)`: the single terminal slot keeps the latest.
  pure def emitStopped(s: State, generation: int): State =
    { ...s, terminal: generation }

  // The controller task ends; on every way out it turns `mode` off.
  pure def controllerExits(s: State): State = { ...s, ctrlRunning: false, mode: false }

  // `join_controller`. A controller whose session is dead may emit
  // `Stopped` on its way out; with `mode` still on it always does, with
  // `mode` off only if it was already past its loop check (`emit`).
  pure def joinController(s: State, emit: bool): State =
    if (not(s.ctrlRunning)) s
    else {
      val stopping = not(ctrlSessionAlive(s)) and (s.mode or emit)
      controllerExits(if (stopping) emitStopped(s, s.ctrlGen) else s)
    }

  // `invalidate`: stop and drop the session, next generation, clear events.
  pure def invalidate(s: State): State =
    { ...s, mode: false, ctrlRunning: false, slot: NoSession, gen: s.gen + 1, terminal: 0, linked: false }

  // `ProtocolClient::is_connected`: a link up on a session that runs.
  pure def linkedUp(s: State): bool = s.linked and s.slot.id != 0 and s.slot.alive

  // `ensure`: reuse a live session for the same VIN and key, else replace
  // it (the old one is stopped) under the same generation.
  pure def ensure(s: State, vin: str, key: int): State =
    if (s.slot.id != 0 and s.slot.vin == vin and s.slot.key == key and s.slot.alive) s
    else { ...s, slot: { id: s.nextId, vin: vin, key: key, alive: true }, nextId: s.nextId + 1, linked: false }

  // `start_presence`; `ok` is whether WatchStart and PassiveEntry succeed.
  // The result's `started` field reports success.
  pure def startPresence(s: State, ok: bool, emit: bool): State =
    if (presenceActive(s)) { ...s, started: true }
    else {
      val s1 = joinController(s, emit)
      if (s1.cancelled) { ...s1, started: false }
      else {
        val s2 = ensure(s1, s1.cfgVin, s1.cfgKey)
        if (ok)
          { ...s2, mode: true, started: true, ctrlRunning: true, ctrlGen: s2.gen, ctrlSid: s2.slot.id }
        else { ...s2, started: false }
      }
    }

  // `stop_presence` inside `stop_phone_key_locked`; `radioOk` is whether
  // PassiveEntry(false)/WatchStop/Disconnect succeed (else `invalidate`).
  pure def stopPhoneKeyLocked(s: State, radioOk: bool, emit: bool): State = {
    val s0 = { ...s, enabled: false, retryPending: false }
    if (not(s0.started)) s0
    else {
      val s1 = joinController({ ...s0, mode: false }, emit)
      val s2 = if (s1.slot.id != 0 and s1.slot.alive and not(radioOk)) invalidate(s1) else s1
      // `stop_presence` drops the link.
      { ...s2, started: false, linked: false }
    }
  }

  // ------------------------------------------------- lifecycle.rs rules
  // These three restate `helper/src/lifecycle.rs` one to one.

  // `lifecycle::start`: "running", "notEligible" or "launch".
  pure def startDecision(started: bool, active: bool, isEligible: bool): str =
    if (started and active) "running"
    else if (not(isEligible)) "notEligible"
    else "launch"

  // `lifecycle::maintain`: (stopped, restart).
  pure def maintainDecision(
    stoppedGen: int, generation: int, isEnabled: bool, started: bool, due: bool,
  ): (bool, bool) = {
    val stopped = stoppedGen != 0 and stoppedGen == generation
    (stopped, isEnabled and due and not(started and not(stopped)))
  }

  // `lifecycle::is_current`
  pure def isCurrent(eventGen: int, generation: int): bool = eventGen >= generation

  // --------------------------------------------------------- Core pieces

  // `start_phone_key`; `Launch { retire_first }` retires when it was started.
  pure def startPhoneKey(s: State, ok: bool, emit: bool): State = {
    val decision = startDecision(s.started, presenceActive(s), eligible(s))
    if (decision == "running") s
    else if (decision == "notEligible") { ...s, started: false, enabled: false }
    else {
      val s1 = { ...s, started: false }
      val s2 = if (s.started) invalidate(s1) else s1
      val s3 = startPresence({ ...s2, enabled: true }, ok, emit)
      { ...s3, retryPending: not(s3.started) }
    }
  }

  // ------------------------------------------------------ executor steps

  action boot = {
    nondet ok = Bool.oneOf()
    nondet emit = Bool.oneOf()
    all {
      st.pc == "boot",
      st' = { ...(if (st.shutdown) st else startPhoneKey(st, ok, emit)), pc: "top" },
    }
  }

  // Top of `run_ble`'s loop: resume first, else `maintain_phone_key`.
  action top = {
    nondet due = Bool.oneOf()
    all {
      st.pc == "top",
      not(st.shutdown),
      if (st.resumeFlag)
        // `handle_resume`, up to dropping the gate: a link up is kept (it
        // can wake the phone), else the session is retired.
        if (linkedUp(st)) st' = { ...st, resumeFlag: false, pc: "resumeStart" }
        else st' = { ...invalidate({ ...st, started: false, terminal: 0 }), resumeFlag: false, pc: "resumeStart" }
      else {
        // `retire_for_maintenance`, up to dropping the gate.
        val decision = maintainDecision(
          st.stoppedCounter, st.gen, st.enabled, st.started, not(st.retryPending) or due,
        )
        val stopped = decision._1
        val s0 = { ...st, stoppedCounter: 0, staleRetire: st.staleRetire or (stopped and working(st)) }
        val s1 = if (stopped) { ...s0, started: false } else s0
        if (decision._2) st' = { ...invalidate(s1), pc: "maintainStart" }
        else st' = { ...s1, pc: "wait" }
      },
    }
  }

  // Gate re-acquired by `start_phone_key` after maintain or resume.
  action restart = {
    nondet ok = Bool.oneOf()
    nondet emit = Bool.oneOf()
    all {
      st.pc == "maintainStart" or st.pc == "resumeStart",
      st' = { ...startPhoneKey(st, ok, emit), pc: if (st.pc == "resumeStart") "top" else "wait" },
    }
  }

  // Requests the executor serves (`dispatch`), or none (timeout or wake).
  action idle = all { st.pc == "wait", st' = { ...st, pc: "top" } }

  action setVin = {
    nondet vin = Vins.oneOf()
    nondet radioOk = Bool.oneOf()
    nondet emit = Bool.oneOf()
    all {
      st.pc == "wait",
      vin != st.cfgVin,
      // `set_config_with_cover_actions` with a VIN change: no restart.
      val s1 = stopPhoneKeyLocked({ ...st, cfgVin: vin, cfgPaired: false }, radioOk, emit)
      st' = { ...invalidate(s1), pc: "top" },
    }
  }

  action setTimeouts = {
    nondet radioOk = Bool.oneOf()
    nondet ok = Bool.oneOf()
    nondet emit = Bool.oneOf()
    all {
      st.pc == "wait",
      // Timeout change: the save retires the session, then the runtime
      // starts it again (`FollowUp::RestartPhoneKey`), the same step.
      val s1 = invalidate(stopPhoneKeyLocked(st, radioOk, emit))
      st' = { ...startPhoneKey(s1, ok, emit), pc: "top" },
    }
  }

  action generateKey = {
    nondet radioOk = Bool.oneOf()
    nondet emit = Bool.oneOf()
    all {
      st.pc == "wait",
      // force: unpair first, stop, retire the session, then a new key.
      val s1 = invalidate(stopPhoneKeyLocked({ ...st, cfgPaired: false }, radioOk, emit))
      st' = { ...s1, cfgKey: if (st.cfgKey == 1) 2 else 1, pc: "top" },
    }
  }

  // `pair`, up to dropping the gate for the NFC wait. Stopping presence
  // also retires the session, so the restart after pairing runs in a new
  // generation that no earlier `Stopped` can match.
  action pairBegin = {
    nondet radioOk = Bool.oneOf()
    nondet emit = Bool.oneOf()
    all {
      st.pc == "wait",
      val s1 = invalidate(stopPhoneKeyLocked(st, radioOk, emit))
      if (s1.cfgVin == "none" or s1.cfgKey == 0) st' = { ...s1, pc: "top" }
      else st' = { ...s1, pairVin: s1.cfgVin, pairKey: s1.cfgKey, pc: "pairNfc" },
    }
  }

  // The NFC wait over the session, then (gate again) mark paired and start.
  action pairEnd = {
    nondet approved = Bool.oneOf()
    nondet ok = Bool.oneOf()
    nondet emit = Bool.oneOf()
    all {
      st.pc == "pairNfc",
      if (st.cancelled) st' = { ...st, pc: "top" }
      else {
        val s1 = ensure(st, st.pairVin, st.pairKey)
        if (not(approved)) st' = { ...s1, pc: "top" }
        else st' = { ...startPhoneKey({ ...s1, cfgPaired: true }, ok, emit), pc: "top" }
      },
    }
  }

  // A vehicle command: `ensure` may replace a dead session in place.
  action runCommand = all {
    st.pc == "wait",
    if (st.cfgVin == "none" or st.cfgKey == 0 or st.cancelled) st' = { ...st, pc: "top" }
    else {
      // Its connect makes a link; with presence on and none up, it is
      // refused (the car not heard: no advertisement here).
      val s1 = ensure(st, st.cfgVin, st.cfgKey)
      st' = { ...s1, linked: if (s1.mode) s1.linked else true, pc: "top" }
    },
  }

  // End of `run_ble` after shutdown: `stop_phone_key`, `reap_session`.
  action finish = {
    nondet radioOk = Bool.oneOf()
    nondet emit = Bool.oneOf()
    all {
      st.pc == "top" or st.pc == "wait",
      st.shutdown,
      st' = { ...invalidate(stopPhoneKeyLocked(st, radioOk, emit)), pc: "done" },
    }
  }

  // ------------------------------------------------------- everyone else

  // Go: the session faults or is stopped underneath us.
  pure def failSession(s: State): State = { ...s, slot: { ...s.slot, alive: false } }

  action sessionFails = all {
    st.slot.id != 0,
    st.slot.alive,
    st' = failSession(st),
  }

  // Go reports a watcher failure: the controller emits Stopped and quits.
  action watchFails = all {
    working(st),
    st' = controllerExits({ ...emitStopped(st, st.ctrlGen), slot: { ...st.slot, alive: false } }),
  }

  // The controller's loop: a dead session makes it emit Stopped and quit;
  // mode off, cancellation or a new generation make it quit silently.
  action controllerLoop = all {
    st.ctrlRunning,
    if (st.mode and not(st.cancelled) and st.ctrlGen == st.gen) all {
      not(ctrlSessionAlive(st)),
      st' = controllerExits(emitStopped(st, st.ctrlGen)),
    }
    else st' = controllerExits(st),
  }

  // Control loop `PhoneState::poll`: a current Stopped wakes the executor.
  action drainEvent = all {
    st.terminal != 0,
    val g = st.terminal
    val current = isCurrent(g, st.gen)
    st' = {
      ...st,
      terminal: 0,
      stoppedCounter: if (current and g > st.stoppedCounter) g else st.stoppedCounter,
    },
  }

  action appResumed = all {
    not(st.shutdown),
    not(st.resumeFlag),
    st' = { ...st, resumeFlag: true },
  }

  // GUI thread: `begin_shutdown` -> `cancel_session` -> `cancel`.
  pure def shutDown(s: State): State = {
    ...s,
    shutdown: true,
    cancelled: true,
    enabled: false,
    mode: false,
    slot: if (s.slot.id != 0) { ...s.slot, alive: false } else s.slot,
  }

  action guiShutdown = all {
    not(st.shutdown),
    st' = shutDown(st),
  }

  // ---------------------------------------------------------------- spec

  action init = {
    nondet vin = Vins.oneOf()
    nondet paired = Bool.oneOf()
    nondet key = Set(0, 1).oneOf()
    st' = initial(vin, paired, key)
  }

  action step = any {
    boot, top, restart, idle, setVin, setTimeouts, generateKey, pairBegin, pairEnd,
    runCommand, finish,
    sessionFails, watchFails, controllerLoop, drainEvent, appResumed, guiShutdown,
  }

  // ------------------------------------------------------------- replay
  // `core/replay_tests.rs` replays traces of `replayStep` against `Core`
  // over the fake Go library. The real controller reacts to a failed
  // session or a shutdown on its own task, promptly but not at a moment
  // a test can pick, so here its reaction comes in the same step. Every
  // other action is `step`'s own; the exhaustive checks use `step`.

  action sessionFailsNoticed = all {
    st.slot.id != 0,
    st.slot.alive,
    val failed = failSession(st)
    st' = if (failed.ctrlRunning and failed.mode and failed.ctrlSid == failed.slot.id)
      controllerExits(emitStopped(failed, failed.ctrlGen))
    else failed,
  }

  // After cancellation the controller quits without reporting.
  action guiShutdownQuiesced = all {
    not(st.shutdown),
    st' = if (st.ctrlRunning) controllerExits(shutDown(st)) else shutDown(st),
  }

  // Without shutdown, which is always possible and would end most runs
  // early; `replayShutdownStep` covers it.
  action replayStep = any {
    boot, top, restart, idle, setVin, setTimeouts, generateKey, pairBegin, pairEnd,
    runCommand, sessionFailsNoticed, watchFails, drainEvent, appResumed,
  }

  action replayShutdownStep = any { replayStep, guiShutdownQuiesced, finish }

  pure def initial(vin: str, paired: bool, key: int): State = {
    cfgVin: vin, cfgPaired: paired and vin != "none", cfgKey: key,
    enabled: false, started: false, retryPending: false,
    gen: 1, mode: false, cancelled: false, slot: NoSession, nextId: 1, terminal: 0, linked: false,
    ctrlRunning: false, ctrlGen: 0, ctrlSid: 0,
    stoppedCounter: 0, resumeFlag: false, shutdown: false,
    pc: "boot", pairVin: "none", pairKey: 0, staleRetire: false,
  }

  // A phone key paired and ready, where most of the lifecycle happens.
  action replayInit = st' = initial("A", true, 1)

  // ----------------------------------------------------------- properties

  // Presence only ever runs for the configured, paired VIN and current key.
  val presenceIdentity =
    working(st) implies (st.slot.vin == st.cfgVin and st.slot.key == st.cfgKey and st.cfgPaired)

  // The lease is only wanted for a paired VIN with a key.
  val enabledOnlyWhenEligible = st.enabled implies eligible(st)

  // A running controller belongs to the current generation.
  val controllerIsCurrent = st.ctrlRunning implies st.ctrlGen == st.gen

  // Lost presence is never forgotten: while the phone key is on and the
  // executor is between operations, presence works, or something will
  // restart it (maintain sees it not started, a Stopped of the current
  // generation is queued, or a controller is still about to report).
  val lossIsNoticed =
    (Set("top", "wait").contains(st.pc) and not(st.shutdown) and st.enabled and not(working(st)))
    implies (
      not(st.started) or st.terminal == st.gen or st.stoppedCounter == st.gen
      or st.ctrlRunning or st.resumeFlag
    )

  // A stale Stopped never retires presence that works.
  val noStaleRetire = not(st.staleRetire)

  // After shutdown nothing is left running or wanted.
  val shutdownIsClean =
    st.pc == "done" implies (not(st.enabled) and not(st.ctrlRunning) and st.slot.id == 0)

  val safety = and {
    presenceIdentity, enabledOnlyWhenEligible, controllerIsCurrent,
    lossIsNoticed, noStaleRetire, shutdownIsClean,
  }
}
