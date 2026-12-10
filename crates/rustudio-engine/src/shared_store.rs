//! Per-DataModel storage. Nested tables refer to arena IDs rather than
//! reference-counting each other: a cycle is collectible when no VM,
//! queued Actor message or registry entry roots it.
use crate::runtime::Xfer;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(super) enum Key { String(Vec<u8>), Number(u64) }

#[derive(Clone)]
pub(super) enum Element { Value(Xfer), Child(u64), Origin(super::origin::Origin) }

#[derive(Clone)]
pub(crate) struct Handle { pub id: u64, _root: Arc<()> }

#[derive(Clone, Default)]
struct Node {
    items: HashMap<Key, Element>,
    root: Weak<()>,
    frozen: bool,
    revision: u64,
    versions: HashMap<Key, u64>,
    cleared: u64,
}

#[derive(Default)]
pub(super) struct Store {
    next: u64,
    nodes: HashMap<u64, Node>,
    names: HashMap<Vec<u8>, u64>,
    last_collect: usize,
}

#[derive(Default, Clone)]
pub(crate) struct Realm(Arc<Mutex<Store>>);

impl Realm {
    pub(super) fn lock(&self) -> MutexGuard<'_, Store> {
        self.0.lock().expect("SharedTable store poisoned")
    }
    /// At a serial resumption point there are no worker operations holding
    /// transient element IDs between a read and wrapping the result.
    pub(crate) fn collect(&self) {
        let mut s = self.lock();
        if s.nodes.len() <= s.last_collect.saturating_mul(2).max(256) { return; }
        let mut todo: Vec<_> = s.names.values().copied().collect();
        todo.extend(s.nodes.iter().filter(|(_, n)| n.root.strong_count() > 0).map(|(&id, _)| id));
        let mut seen = HashSet::new();
        while let Some(id) = todo.pop() {
            if seen.insert(id) {
                todo.extend(s.nodes[&id].items.values().filter_map(|v| match v {
                    Element::Child(id) => Some(*id), Element::Value(_) | Element::Origin(_) => None,
                }));
            }
        }
        s.nodes.retain(|k, _| seen.contains(k));
        s.last_collect = s.nodes.len();
    }
}

impl Store {
    pub fn handle(&mut self, id: u64) -> Handle {
        let node = self.nodes.get_mut(&id).expect("live SharedTable");
        let root = node.root.upgrade().unwrap_or_else(|| {
            let root = Arc::new(());
            node.root = Arc::downgrade(&root);
            root
        });
        Handle { id, _root: root }
    }
    pub fn new_table(&mut self) -> Handle {
        self.next += 1;
        self.nodes.insert(self.next, Node::default());
        self.handle(self.next)
    }
    pub fn get_named(&mut self, name: Vec<u8>) -> Handle {
        if let Some(&id) = self.names.get(&name) { return self.handle(id); }
        let h = self.new_table();
        self.names.insert(name, h.id);
        h
    }
    pub fn set_named(&mut self, name: Vec<u8>, id: Option<u64>) {
        if let Some(id) = id { self.names.insert(name, id); } else { self.names.remove(&name); }
    }
    pub fn frozen(&self, id: u64) -> bool { self.nodes[&id].frozen }
    pub fn size(&self, id: u64) -> usize { self.nodes[&id].items.len() }
    pub fn entries(&self, id: u64) -> HashMap<Key, Element> { self.nodes[&id].items.clone() }
    pub fn get(&self, id: u64, key: &Key) -> (u64, Option<Element>) {
        let n = &self.nodes[&id];
        (n.versions.get(key).copied().unwrap_or(n.cleared), n.items.get(key).cloned())
    }
    fn write(&mut self, id: u64) -> Result<&mut Node, &'static str> {
        let n = self.nodes.get_mut(&id).expect("live SharedTable");
        if n.frozen { return Err("attempt to modify a readonly table"); }
        n.revision += 1;
        Ok(n)
    }
    pub fn set(&mut self, id: u64, k: Key, v: Option<Element>) -> Result<(), &'static str> {
        let n = self.write(id)?;
        n.versions.insert(k.clone(), n.revision);
        if let Some(v) = v { n.items.insert(k, v); } else { n.items.remove(&k); }
        Ok(())
    }
    pub fn clear(&mut self, id: u64) -> Result<(), &'static str> {
        let n = self.write(id)?;
        n.items.clear();
        n.versions.clear();
        n.cleared = n.revision;
        Ok(())
    }
    pub fn copy(&mut self, id: u64, deep: bool, freeze: bool) -> Handle {
        let first = self.new_table();
        let mut remap = HashMap::from([(id, first.id)]);
        let mut pending = vec![(id, first.id)];
        while let Some((src, dst)) = pending.pop() {
            let mut items = self.entries(src);
            if deep {
                for element in items.values_mut() {
                    if let Element::Child(child) = element {
                        let mapped = remap.entry(*child).or_insert_with(|| {
                            let h = self.new_table(); pending.push((*child, h.id)); h.id
                        });
                        *child = *mapped;
                    }
                }
            }
            let n = self.nodes.get_mut(&dst).expect("copy allocated");
            n.items = items;
            n.frozen = freeze;
        }
        first
    }
}
