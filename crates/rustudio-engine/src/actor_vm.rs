//! An Actor owns its Lua state and all its suspended stacks. On native targets
//! each Actor runs on its own OS worker thread and only typed, owned engine
//! data crosses its channel; on wasm32 the worker executes in-process on the
//! main thread while preserving isolated VMs and parallel write isolation.
use super::*;
use actor_snapshot::Snapshot;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc;

pub(super) type Resources = (crate::sharedtable::Realm, domains::assets_cloud::scene::Blocked);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase { Serial, Parallel }

pub(super) struct Local {
    pub actor: Ref,
    pub phase: Phase,
    wanted: Table,
    serial: Vec<(Thread, Vec<Value>)>,
    parallel: Vec<(Thread, Vec<Value>)>,
}

impl Local {
    pub fn retain(&mut self, mut keep: impl FnMut(&Thread) -> bool) {
        self.serial.retain(|(th, _)| keep(th));
        self.parallel.retain(|(th, _)| keep(th));
    }
}

#[derive(Clone)]
pub(super) struct Message {
    pub actor: Ref,
    pub topic: String,
    pub args: Vec<actor_value::Payload>,
}

pub(super) fn install(lua: &Lua) -> mlua::Result<()> {
    let g = lua.globals();
    g.set("__rs_actor_owns", lua.create_function(|lua, r: Option<LInst>| {
        Ok(lua.app_data_ref::<Local>().is_some_and(|a| r.is_none_or(|r| r.0 == a.actor)))
    })?)?;
    lua.globals().set("__rs_actor_phase", lua.create_function(|lua, (th, parallel): (Thread, bool)| {
        let mut a = lua.app_data_mut::<Local>().ok_or_else(|| rt_err("rustudio: phase switch requires an Actor"))?;
        let phase = if parallel { Phase::Parallel } else { Phase::Serial };
        if a.phase == phase { return Ok(false); }
        a.wanted.raw_set(th.clone(), parallel)?;
        match phase {
            Phase::Parallel => a.parallel.push((th, Vec::new())),
            Phase::Serial => a.serial.push((th, Vec::new())),
        }
        Ok(true)
    })?)?;
    lua.globals().set("__rs_actor_send", lua.create_function(|lua, (actor, topic, args): (LInst, String, Variadic<Value>)| {
        let msg = Message { actor: actor.0, topic, args: args.iter().map(actor_value::Payload::pack).collect::<mlua::Result<_>>()? };
        world(lua)?.actor_messages.push(msg);
        Ok(())
    })?)
}

pub(super) fn inherit(lua: &Lua, th: &Thread) -> mlua::Result<()> {
    if let Some(a) = lua.app_data_ref::<Local>() {
        a.wanted.raw_set(th, a.phase == Phase::Parallel)?;
    }
    Ok(())
}

pub(super) fn set_parallel(lua: &Lua, th: &Thread, parallel: bool) -> mlua::Result<()> {
    if let Some(a) = lua.app_data_ref::<Local>() {
        a.wanted.raw_set(th, parallel)?;
    }
    Ok(())
}

pub(super) fn signal_thread(lua: &Lua, f: &Function, parallel: bool) -> mlua::Result<Thread> {
    let th = domains::assets_cloud::scene::create_thread(lua, f.clone())?;
    set_parallel(lua, &th, parallel)?;
    Ok(th)
}

pub(super) fn route(lua: &Lua, th: &Thread, args: Vec<Value>) -> mlua::Result<Option<Vec<Value>>> {
    let Some(mut a) = lua.app_data_mut::<Local>() else { return Ok(Some(args)) };
    let desired: Option<bool> = a.wanted.raw_get(th)?;
    match (a.phase, desired) {
        (Phase::Serial, Some(true)) => a.parallel.push((th.clone(), args)),
        (Phase::Parallel, Some(false)) => a.serial.push((th.clone(), args)),
        (phase, None) => {
            a.wanted.raw_set(th, phase == Phase::Parallel)?;
            return Ok(Some(args));
        }
        _ => return Ok(Some(args)),
    }
    Ok(None)
}

pub(super) fn parallel(lua: &Lua) -> bool {
    lua.app_data_ref::<Local>().is_some_and(|a| a.phase == Phase::Parallel)
}

pub(super) fn require_serial(lua: &Lua) -> mlua::Result<()> {
    if parallel(lua) { return Err(rt_err("rustudio: DataModel write requires the serial Actor phase")); }
    Ok(())
}

pub(super) fn check_method(lua: &Lua, class: &str, name: &str) -> mlua::Result<()> {
    if parallel(lua) && !rustudio_core::api::get()
        .and_then(|api| api.lookup(class, name)).is_some_and(|(_, m)| m.thread_safety == rustudio_core::api::ThreadSafety::Safe) {
        return Err(rt_err(format!("rustudio: {class}.{name} requires the serial Actor phase")));
    }
    Ok(())
}

pub(super) fn check_read(lua: &Lua, class: &str, name: &str) -> mlua::Result<()> {
    if parallel(lua) && rustudio_core::api::get().and_then(|api| api.lookup(class, name))
        .is_some_and(|(_, m)| m.kind == rustudio_core::api::Kind::Property && m.thread_safety == rustudio_core::api::ThreadSafety::Unsafe) {
        return Err(rt_err(format!("rustudio: reading {class}.{name} requires the serial Actor phase")));
    }
    Ok(())
}

pub(super) enum Serial {
    Start(Ref, u8),
    Message(Message),
    Event(Ref, String, Vec<actor_value::Payload>, u64),
    Resume,
    Timers(f64),
    Stop(Vec<Ref>, bool),
}

pub(super) struct Pending { pub parallel: bool }

pub(super) struct ParallelResult {
    pub output: Vec<(Level, String)>,
    pub messages: Vec<Message>,
    pub serial: bool,
    pub listeners: actor_scheduler::Listeners,
}

fn init_actor_rt(actor: Ref, resources: Resources) -> Result<Runtime, String> {
    let rt = Runtime::new_vm(Some(resources))?;
    let wanted = rt.lua.create_table().and_then(|t| {
        let mt = rt.lua.create_table()?;
        mt.raw_set("__mode", "k")?;
        t.set_metatable(Some(mt))?;
        Ok(t)
    }).map_err(|e| e.to_string())?;
    rt.lua.set_app_data(Local { actor, phase: Phase::Serial, wanted, serial: vec![], parallel: vec![] });
    Ok(rt)
}

fn exec_roots(rt: &Runtime) -> (Vec<Ref>, Vec<Ref>) {
    crate::sharedtable::prune_originals(&rt.lua);
    let mut c = rt.lua.app_data_mut::<Cache>().expect("Actor cache");
    let Cache { weak, slots, fresh, .. } = &mut *c;
    slots.retain(|_, slot| weak.as_ref().is_some_and(|t| t.raw_get::<bool>(*slot).unwrap_or(true)));
    let roots = slots.keys().copied().collect();
    (roots, std::mem::take(fresh))
}

fn exec_serial(
    rt: &Runtime,
    bound: &mut bool,
    queues: &mut LocalQueues,
    s: Box<SideState>,
    action: Serial,
) -> (Box<SideState>, Pending) {
    let q = std::mem::take(queues);
    rt.lua.set_app_data(World::join(s, q));
    if !*bound {
        match rt.bind_globals() {
            Ok(()) => *bound = true,
            Err(e) => report(&rt.lua, &e),
        }
    }
    if *bound {
        if let Err(e) = serial(rt, action) { report(&rt.lua, &e); }
    }
    let w = rt.lua.remove_app_data::<World>().expect("worker owns serial world");
    let (s, q) = w.split();
    *queues = q;
    let pending = Pending {
        parallel: rt.lua.app_data_ref::<Local>().is_some_and(|a| !a.parallel.is_empty()),
    };
    (s, pending)
}

fn exec_parallel(
    rt: &Runtime,
    actor: Ref,
    queues: &mut LocalQueues,
    snapshot: Arc<Snapshot>,
) -> ParallelResult {
    let world = snapshot.view(actor, queues.conn_seq);
    drop(snapshot);
    rt.lua.set_app_data(world);
    let waiting = {
        let mut a = rt.lua.app_data_mut::<Local>().expect("Actor Local");
        a.phase = Phase::Parallel;
        std::mem::take(&mut a.parallel)
    };
    for (th, args) in waiting { resume(&rt.lua, &th, args); }
    let mut a = rt.lua.app_data_mut::<Local>().expect("Actor Local");
    a.phase = Phase::Serial;
    let serial = !a.serial.is_empty();
    drop(a);
    let mut w = rt.lua.remove_app_data::<World>().expect("worker owns parallel snapshot");
    queues.conn_seq = w.conn_seq;
    let result = ParallelResult {
        output: std::mem::take(&mut w.output),
        messages: std::mem::take(&mut w.actor_messages),
        serial,
        listeners: std::mem::take(&mut w.actor_listeners),
    };
    drop(w); // release the read lease before acknowledging the barrier
    result
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct PendingResult<T>(mpsc::Receiver<T>);

#[cfg(not(target_arch = "wasm32"))]
impl<T> PendingResult<T> {
    pub fn recv(self) -> T {
        self.0.recv().expect("Actor worker stopped")
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) struct PendingResult<T>(T);

#[cfg(target_arch = "wasm32")]
impl<T> PendingResult<T> {
    pub fn recv(self) -> T {
        self.0
    }
}

#[cfg(not(target_arch = "wasm32"))]
enum Job {
    Serial(Box<SideState>, Serial, mpsc::Sender<(Box<SideState>, Pending)>),
    Parallel(Arc<Snapshot>, mpsc::Sender<ParallelResult>),
    Roots(mpsc::Sender<(Vec<Ref>, Vec<Ref>)>),
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct Worker {
    tx: Option<mpsc::Sender<Job>>,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Worker {
    pub fn new(actor: Ref, resources: Resources) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let join = std::thread::Builder::new().name("luau-actor".into()).spawn(move || {
            let rt = match init_actor_rt(actor, resources) {
                Ok(rt) => rt,
                Err(e) => { let _ = ready.send(Err(e)); return }
            };
            if ready.send(Ok(())).is_err() { return; }
            let mut queues = LocalQueues { actor_owner: Some(actor), ..Default::default() };
            let mut bound = false;
            for job in rx {
                match job {
                    Job::Roots(reply) => {
                        if reply.send(exec_roots(&rt)).is_err() { break; }
                    }
                    Job::Serial(s, action, reply) => {
                        let out = exec_serial(&rt, &mut bound, &mut queues, s, action);
                        if reply.send(out).is_err() { break; }
                    }
                    Job::Parallel(snapshot, reply) => {
                        let result = exec_parallel(&rt, actor, &mut queues, snapshot);
                        if reply.send(result).is_err() { break; }
                    }
                }
            }
        }).map_err(|e| e.to_string())?;
        started.recv().map_err(|e| e.to_string())??;
        Ok(Self { tx: Some(tx), join: Some(join) })
    }

    pub fn serial(&self, s: Box<SideState>, job: Serial) -> (Box<SideState>, Pending) {
        let (tx, rx) = mpsc::channel();
        self.tx.as_ref().expect("live Actor").send(Job::Serial(s, job, tx)).expect("Actor thread stopped");
        rx.recv().expect("Actor thread stopped with serial DataModel")
    }

    pub fn parallel(&self, s: Arc<Snapshot>) -> PendingResult<ParallelResult> {
        let (tx, rx) = mpsc::channel();
        self.tx.as_ref().expect("live Actor").send(Job::Parallel(s, tx)).expect("Actor thread stopped");
        PendingResult(rx)
    }

    pub fn roots(&self) -> PendingResult<(Vec<Ref>, Vec<Ref>)> {
        let (tx, rx) = mpsc::channel();
        self.tx.as_ref().expect("live Actor").send(Job::Roots(tx)).expect("Actor thread stopped");
        PendingResult(rx)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Worker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(j) = self.join.take() {
            if j.join().is_err() { eprintln!("rustudio: Actor worker panicked"); }
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) struct Worker {
    actor: Ref,
    rt: Runtime,
    queues: std::cell::RefCell<LocalQueues>,
    bound: std::cell::Cell<bool>,
}

#[cfg(target_arch = "wasm32")]
impl Worker {
    pub fn new(actor: Ref, resources: Resources) -> Result<Self, String> {
        let rt = init_actor_rt(actor, resources)?;
        let queues = LocalQueues { actor_owner: Some(actor), ..Default::default() };
        Ok(Self {
            actor,
            rt,
            queues: std::cell::RefCell::new(queues),
            bound: std::cell::Cell::new(false),
        })
    }

    pub fn serial(&self, s: Box<SideState>, job: Serial) -> (Box<SideState>, Pending) {
        let mut bound = self.bound.get();
        let mut queues = self.queues.borrow_mut();
        let out = exec_serial(&self.rt, &mut bound, &mut queues, s, job);
        self.bound.set(bound);
        out
    }

    pub fn parallel(&self, s: Arc<Snapshot>) -> PendingResult<ParallelResult> {
        let mut queues = self.queues.borrow_mut();
        PendingResult(exec_parallel(&self.rt, self.actor, &mut queues, s))
    }

    pub fn roots(&self) -> PendingResult<(Vec<Ref>, Vec<Ref>)> {
        PendingResult(exec_roots(&self.rt))
    }
}

fn serial(rt: &Runtime, action: Serial) -> mlua::Result<()> {
    let lua = &rt.lua;
    match action {
        Serial::Start(r, ident) => rt.run_script_as(r, ident),
        Serial::Resume => {
            let threads = std::mem::take(&mut lua.app_data_mut::<Local>().expect("Actor Local").serial);
            for (th, args) in threads { resume(lua, &th, args); }
        }
        Serial::Message(m) => {
            let seq = world(lua)?.conn_seq;
            let args = m.args.iter().map(|x| x.unpack(lua)).collect::<mlua::Result<Vec<_>>>()?;
            signal_timing::deliver_deferred(lua, m.actor, format!("ActorMessage:{}", m.topic), args, seq, 0);
        }
        Serial::Event(r, name, args, seq) => {
            let args = args.iter().map(|x| x.unpack(lua)).collect::<mlua::Result<Vec<_>>>()?;
            signal_timing::deliver_deferred(lua, r, name, args, seq, 0);
        }
        Serial::Timers(dt) => rt.step_actor_timers(dt),
        Serial::Stop(ids, retired) => {
            stop_script_callbacks(lua, &ids.into_iter().collect(), retired);
        }
    }
    native_drain(lua);
    rt.dispatch();
    Ok(())
}
