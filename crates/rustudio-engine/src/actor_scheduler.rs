use super::*;
use actor_vm::{Local, Serial, Worker};
use actor_snapshot::Snapshot;
use std::{cell::RefCell, rc::Rc};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Scheduler {
    workers: Vec<(Ref, Worker)>,
    parallel: BTreeSet<usize>,
    serial: BTreeSet<usize>,
}

pub(super) type Host = Rc<RefCell<Scheduler>>;

fn host(lua: &Lua) -> Option<Host> {
    lua.app_data_ref::<Host>().map(|h| Rc::clone(&h))
}

pub(super) fn start(rt: &Runtime, actor: Ref, script: Ref, ident: u8) {
    let host = host(&rt.lua).expect("host scheduler");
    let mut scheduler = host.borrow_mut();
    let id = match scheduler.workers.iter().position(|(id, _)| *id == actor) {
        Some(i) => i,
        None => match Worker::new(actor, (
            rt.lua.app_data_ref::<crate::sharedtable::Realm>().expect("SharedTable realm").clone(),
            rt.lua.app_data_ref::<domains::assets_cloud::scene::Blocked>().expect("class access index").clone(),
        )) {
            Ok(w) => { scheduler.workers.push((actor, w)); scheduler.workers.len() - 1 }
            Err(e) => {
                if let Ok(mut w) = world(&rt.lua) { w.output.push((Level::Error, e)); }
                return;
            }
        },
    };
    scheduler.run(&rt.lua, id, Serial::Start(script, ident));
}

impl Scheduler {
    fn run(&mut self, lua: &Lua, i: usize, action: Serial) {
        let w = lua.remove_app_data::<World>().expect("host owns serial DataModel");
        let (s, local) = w.split();
        let (s, pending) = self.workers[i].1.serial(s, action);
        lua.set_app_data(World::join(s, local));
        if pending.parallel { self.parallel.insert(i); } else { self.parallel.remove(&i); }
    }

    fn pump(&mut self, lua: &Lua) -> bool {
        let (messages, events, stops) = {
            let Some(mut w) = lua.app_data_mut::<World>() else { return false };
            (std::mem::take(&mut w.actor_messages), std::mem::take(&mut w.actor_events), std::mem::take(&mut w.actor_stops))
        };
        let work = !(messages.is_empty() && events.is_empty() && stops.is_empty() && self.parallel.is_empty() && self.serial.is_empty());
        for (source, ids, retired) in stops {
            for i in 0..self.workers.len() {
                self.run(lua, i, Serial::Stop(ids.clone(), retired));
            }
            if source.is_some() { stop_script_callbacks(lua, &ids.into_iter().collect(), retired); }
        }
        for event in events {
            if let Some(i) = self.workers.iter().position(|(a, _)| Some(*a) == event.target) {
                self.run(lua, i, Serial::Event(event.r, event.name, event.args, event.seq));
            } else if event.target.is_none() {
                let args = event.args.iter().map(|x| x.unpack(lua)).collect::<mlua::Result<Vec<_>>>();
                match args {
                    Ok(args) => signal_timing::deliver_deferred(lua, event.r, event.name, args, event.seq, 0),
                    Err(e) => report(lua, &e),
                }
            }
        }
        for m in messages {
            if let Some(i) = self.workers.iter().position(|(r, _)| *r == m.actor) {
                self.run(lua, i, Serial::Message(m));
            }
        }
        if let Some(mut w) = lua.app_data_mut::<World>() {
            for i in (0..self.workers.len()).rev() {
                let actor = self.workers[i].0;
                if w.destroyed.contains(&actor) {
                    let last = self.workers.len() - 1;
                    self.workers.swap_remove(i);
                    for pending in [&mut self.parallel, &mut self.serial] {
                        pending.remove(&i);
                        if pending.remove(&last) { pending.insert(i); }
                    }
                    w.actor_listeners.retain(|_, targets| { targets.remove(&Some(actor)); !targets.is_empty() });
                }
            }
        }
        for i in std::mem::take(&mut self.serial) { self.run(lua, i, Serial::Resume); }
        if !self.parallel.is_empty() {
            let snapshot = {
                let mut w = lua.app_data_mut::<World>().expect("host world");
                Arc::new(Snapshot::capture(&mut w))
            };
            // Send every runnable Actor before waiting for any one of them.
            let pending: Vec<_> = std::mem::take(&mut self.parallel).into_iter()
                .map(|i| (i, self.workers[i].1.parallel(Arc::clone(&snapshot)))).collect();
            for (i, rx) in pending {
                let result = rx.recv();
                let mut w = lua.app_data_mut::<World>().expect("host world");
                w.output.extend(result.output);
                w.actor_messages.extend(result.messages);
                for ((r, name), listeners) in result.listeners {
                    w.actor_listeners.entry((r, name.clone())).or_default().extend(listeners);
                    w.note_touch_interest(r, &name);
                    w.listening.insert(r);
                }
                if result.serial { self.serial.insert(i); }
            }
            let snapshot = Arc::into_inner(snapshot).expect("all Actor read jobs acknowledged");
            lua.app_data_mut::<World>().expect("host world").doc = Some(Arc::into_inner(snapshot.doc).expect("all Actor read leases released"));
        }
        work
    }
}

pub(super) fn pump(lua: &Lua) -> bool {
    if lua.app_data_ref::<Local>().is_some() { return false; }
    host(lua).is_some_and(|s| s.borrow_mut().pump(lua))
}

pub(super) fn timers(lua: &Lua, dt: f64) {
    if let Some(host) = host(lua) {
        let mut s = host.borrow_mut();
        for i in 0..s.workers.len() { s.run(lua, i, Serial::Timers(dt)); }
    }
}

pub(super) fn roots(lua: &Lua) -> (HashSet<Ref>, Vec<Ref>) {
    let mut roots = HashSet::new();
    let mut fresh = Vec::new();
    if let Some(host) = host(lua) {
        let pending: Vec<_> = host.borrow().workers.iter().map(|(_, w)| w.roots()).collect();
        for rx in pending {
            let (r, f) = rx.recv();
            roots.extend(r);
            fresh.extend(f);
        }
    }
    (roots, fresh)
}

pub(super) struct Event {
    target: Option<Ref>,
    r: Ref,
    name: String,
    args: Vec<actor_value::Payload>,
    seq: u64,
}

pub(super) type Listeners = HashMap<(Ref, String), HashMap<Option<Ref>, u64>>;

pub(super) fn listen(lua: &Lua, r: Ref, name: &str, seq: u64) {
    let actor = lua.app_data_ref::<Local>().map(|a| a.actor);
    if let Some(mut w) = lua.app_data_mut::<World>() {
        w.actor_listeners.entry((r, name.to_owned())).or_default().insert(actor, seq);
    }
}

pub(super) fn forget(lua: &Lua, key: &(Ref, String)) {
    let Some(signals) = lua.app_data_ref::<Signals>() else { return; };
    if signals.conns.contains_key(key) || signals.waiters.contains_key(key) { return; }
    if let Some(mut w) = lua.app_data_mut::<World>() {
        let actor = w.actor_owner;
        if let Some(targets) = w.actor_listeners.get_mut(key) {
            targets.remove(&actor);
            if targets.is_empty() { w.actor_listeners.remove(key); }
        }
    }
}

pub(super) fn multicast(w: &mut World, r: Ref, name: &str, args: &[Value]) {
    if !w.has_actors { return; }
    if let Some(list) = w.actor_listeners.get(&(r, name.into())) {
        if !list.keys().any(|&target| target != w.actor_owner) { return; }
        let args = match args.iter().map(actor_value::Payload::pack).collect::<mlua::Result<Vec<_>>>() {
            Ok(args) => args,
            Err(e) => { w.output.push((Level::Error, describe_error(&e))); return; }
        };
        for (&target, &seq) in list {
            if target != w.actor_owner {
                w.actor_events.push(Event { target, r, name: name.into(), args: args.clone(), seq });
            }
        }
    }
}
