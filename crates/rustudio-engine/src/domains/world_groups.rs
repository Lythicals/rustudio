//! Collision group registries and API for `PhysicsService` and `WorldRoot`
//! (`Workspace` + per-`WorldModel` registries).
//!
//! Adapted from `roblox-engine-emulator` (`src/services/physics.rs`) to match
//! Roblox's exact argument evaluation order, type casting, signed 32-bit
//! collision masks, slot reuse, client/server guards, and per-`WorldModel`
//! registries, while keeping `world(lua).groups` synchronized for physics and
//! spatial queries.

use std::collections::HashMap;

use mlua::{Lua, MultiValue, Value};
use rbx_dom_weak::types::{Ref, Variant};
use rbx_dom_weak::ustr;
use rustudio_core::collision_groups::{DEFAULT, MAX_GROUPS, MAX_NAME_LEN};
use rustudio_core::doc;

use crate::runtime::*;
use crate::runtime::ext::{cast_bytes_param, cast_type_name};

use super::util::{none, one};

#[derive(Clone)]
struct Registry {
    names: [Option<Vec<u8>>; MAX_GROUPS],
    masks: [u32; MAX_GROUPS],
}

impl Registry {
    fn new() -> Self {
        let mut names: [Option<Vec<u8>>; MAX_GROUPS] = std::array::from_fn(|_| None);
        names[0] = Some(DEFAULT.as_bytes().to_vec());
        Self { names, masks: [u32::MAX; MAX_GROUPS] }
    }

    fn id(&self, name: &[u8]) -> Option<usize> {
        self.names.iter().position(|n| n.as_deref() == Some(name))
    }

    fn full(&self) -> bool {
        self.names.iter().all(Option::is_some)
    }

    fn add(&mut self, name: &[u8]) -> usize {
        let id = self.names.iter().position(Option::is_none).expect("free collision group slot");
        self.names[id] = Some(name.to_vec());
        self.masks[id] = u32::MAX;
        id
    }

    fn remove(&mut self, id: usize) {
        self.names[id] = None;
        for m in &mut self.masks {
            *m |= 1u32 << id;
        }
    }

    fn set_collidable(&mut self, a: usize, b: usize, on: bool) {
        if on {
            self.masks[a] |= 1u32 << b;
            self.masks[b] |= 1u32 << a;
        } else {
            self.masks[a] &= !(1u32 << b);
            self.masks[b] &= !(1u32 << a);
        }
    }

    fn list(&self, lua: &Lua, with_id: bool) -> mlua::Result<mlua::Table> {
        let list = lua.create_table()?;
        for (id, name) in self.names.iter().enumerate() {
            let Some(name) = name else { continue };
            let entry = lua.create_table_with_capacity(0, 3)?;
            if with_id {
                entry.raw_set("id", id as f64)?;
            }
            entry.raw_set("mask", self.masks[id] as i32 as f64)?;
            entry.raw_set("name", lua.create_string(name)?)?;
            list.raw_push(entry)?;
        }
        Ok(list)
    }

    /// Synchronize shared `rustudio_core::collision_groups::CollisionGroups`
    /// from this registry so physics and spatial queries observe the latest
    /// registered groups and masks.
    fn sync_to_core(&self, lua: &Lua) -> mlua::Result<()> {
        let shared = world(lua)?.groups.clone();
        let mut cg = shared.lock().map_err(|_| rt_err("collision groups poisoned"))?;
        // Encode in Workspace.CollisionGroupData binary format (version 1)
        // which `CollisionGroups::load_data` decodes directly.
        let count = self.names.iter().filter(|n| n.is_some()).count();
        let mut buf = Vec::with_capacity(2 + count * 16);
        buf.push(1u8);
        buf.push(count as u8);
        for (id, name) in self.names.iter().enumerate() {
            let Some(name) = name else { continue };
            buf.push(id as u8);
            buf.push(4u8);
            buf.extend_from_slice(&self.masks[id].to_le_bytes());
            let len = name.len().min(255);
            buf.push(len as u8);
            buf.extend_from_slice(&name[..len]);
        }
        cg.load_data(&buf);
        Ok(())
    }

    /// Seed from `world(lua).groups` on first access so place-loaded
    /// `Workspace.CollisionGroupData` is preserved.
    fn from_core(lua: &Lua) -> mlua::Result<Self> {
        let mut reg = Self::new();
        let shared = world(lua)?.groups.clone();
        let cg = shared.lock().map_err(|_| rt_err("collision groups poisoned"))?;
        let names = cg.names().to_vec();
        for (id, n) in names.iter().enumerate() {
            if id >= MAX_GROUPS || n.is_empty() {
                continue;
            }
            reg.names[id] = Some(n.as_bytes().to_vec());
            let (_, mask) = cg.bits(n);
            // `cg.bits` only sets bits for existing groups; Roblox leaves
            // unoccupied bits set (1) so Default starts at u32::MAX (-1).
            let mut full_mask = u32::MAX;
            for (other_id, other) in names.iter().enumerate() {
                if other_id < MAX_GROUPS && !other.is_empty() && (mask & (1u32 << other_id)) == 0 {
                    full_mask &= !(1u32 << other_id);
                }
            }
            reg.masks[id] = full_mask;
        }
        Ok(reg)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Shared,
    Model(Ref),
}

pub struct GroupState {
    shared: Option<Registry>,
    models: HashMap<Ref, Registry>,
    default_reg: Registry,
    warned_deprecated: u8,
}

impl Default for GroupState {
    fn default() -> Self {
        Self {
            shared: None,
            models: HashMap::new(),
            default_reg: Registry::new(),
            warned_deprecated: 0,
        }
    }
}

const WARN_CREATE: u8 = 1;
const WARN_GET_NAME: u8 = 2;
const WARN_SET_PART: u8 = 4;

fn warn_once(lua: &Lua, bit: u8, method: &str, replacement: &str) -> mlua::Result<()> {
    let mut st = lua.app_data_mut::<GroupState>().ok_or_else(|| rt_err("world group state missing"))?;
    if st.warned_deprecated & bit != 0 {
        return Ok(());
    }
    st.warned_deprecated |= bit;
    drop(st);
    let msg = if replacement.is_empty() {
        format!("{method} is deprecated. More info: https://devforum.roblox.com/t/updates-to-collision-groups/1990215")
    } else {
        format!("{method} is deprecated, please use {replacement} instead. More info: https://devforum.roblox.com/t/updates-to-collision-groups/1990215")
    };
    world(lua)?.output.push((rustudio_core::log::Level::Warn, msg));
    Ok(())
}

pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(GroupState::default());
    Ok(())
}

pub fn on_enter(lua: &Lua) {
    if let Some(mut st) = lua.app_data_mut::<GroupState>() {
        st.shared = None;
        st.models.clear();
        st.warned_deprecated = 0;
    }
}

fn ensure_shared(lua: &Lua) -> mlua::Result<()> {
    let need = lua.app_data_ref::<GroupState>().is_some_and(|s| s.shared.is_none());
    if need {
        let reg = Registry::from_core(lua)?;
        if let Some(mut st) = lua.app_data_mut::<GroupState>() {
            st.shared = Some(reg);
        }
    }
    Ok(())
}

fn read_reg<R>(lua: &Lua, owner: Owner, f: impl FnOnce(&Registry) -> R) -> mlua::Result<R> {
    if owner == Owner::Shared {
        ensure_shared(lua)?;
    }
    let st = lua.app_data_ref::<GroupState>().ok_or_else(|| rt_err("world group state missing"))?;
    Ok(match owner {
        Owner::Shared => f(st.shared.as_ref().unwrap_or(&st.default_reg)),
        Owner::Model(id) => f(st.models.get(&id).unwrap_or(&st.default_reg)),
    })
}

fn write_reg<R>(lua: &Lua, owner: Owner, f: impl FnOnce(&mut Registry) -> mlua::Result<R>) -> mlua::Result<R> {
    if owner == Owner::Shared {
        ensure_shared(lua)?;
    }
    let (res, sync_shared) = {
        let mut st = lua.app_data_mut::<GroupState>().ok_or_else(|| rt_err("world group state missing"))?;
        match owner {
            Owner::Shared => {
                let reg = st.shared.get_or_insert_with(Registry::new);
                (f(reg)?, true)
            }
            Owner::Model(id) => {
                let reg = st.models.entry(id).or_insert_with(Registry::new);
                (f(reg)?, false)
            }
        }
    };
    if sync_shared {
        let reg_clone = lua.app_data_ref::<GroupState>().and_then(|s| s.shared.clone());
        if let Some(r) = reg_clone {
            r.sync_to_core(lua)?;
        }
    }
    Ok(res)
}

fn owner_of(class: &str, this: Ref) -> Owner {
    if doc::is_a(class, "WorldModel") {
        Owner::Model(this)
    } else {
        Owner::Shared
    }
}

fn check_server_only(lua: &Lua, owner: Owner) -> mlua::Result<()> {
    if owner == Owner::Shared && world(lua)?.side == Side::Client && world(lua)?.mode != RunMode::Edit {
        return Err(rt_err("This API can only be used on the server!"));
    }
    Ok(())
}

fn arg(args: &MultiValue, i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Nil)
}

fn name_arg(lua: &Lua, args: &MultiValue, index: usize) -> mlua::Result<Vec<u8>> {
    let v = arg(args, index);
    if matches!(v, Value::Nil) {
        return Err(rt_err(format!("Argument {index} missing or nil")));
    }
    cast_bytes_param(lua, &v, index, true)
}

fn bool_arg(args: &MultiValue, index: usize) -> mlua::Result<bool> {
    let v = arg(args, index);
    match &v {
        Value::Nil => Err(rt_err(format!("Argument {index} missing or nil"))),
        Value::Boolean(b) => Ok(*b),
        Value::Number(n) => Ok(*n != 0.0),
        Value::Integer(n) => Ok(*n != 0),
        Value::String(s) if s.as_bytes().eq_ignore_ascii_case(b"true") => Ok(true),
        Value::String(s) if s.as_bytes().eq_ignore_ascii_case(b"false") => Ok(false),
        other => Err(rt_err(format!("Unable to cast {} to bool", cast_type_name(other)))),
    }
}

fn id_arg(lua: &Lua, args: &MultiValue, index: usize) -> mlua::Result<Option<usize>> {
    let v = arg(args, index);
    let number = match &v {
        Value::Nil => return Err(rt_err(format!("Argument {index} missing or nil"))),
        Value::Number(n) => *n,
        Value::Integer(n) => *n as f64,
        Value::Boolean(b) => *b as u8 as f64,
        Value::String(_) => match lua.coerce_number(v.clone()).ok().flatten() {
            Some(n) => n,
            None => return Err(rt_err("Unable to cast string to int")),
        },
        other => return Err(rt_err(format!("Unable to cast {} to int", cast_type_name(other)))),
    };
    let rounded = number.round();
    Ok((0.0..MAX_GROUPS as f64).contains(&rounded).then_some(rounded as usize))
}

fn instance_arg(args: &MultiValue, index: usize) -> mlua::Result<Option<Ref>> {
    let v = arg(args, index);
    if matches!(v, Value::Nil) {
        return Ok(None);
    }
    match opt_inst(&v) {
        Some(r) => Ok(Some(r)),
        None => Err(rt_err("Unable to cast value to Object")),
    }
}

fn check_name(name: &[u8]) -> mlua::Result<()> {
    if name.is_empty() {
        Err(rt_err("Collision group requires a valid name."))
    } else if name == DEFAULT.as_bytes() {
        Err(rt_err("Can not use/change the Default collision group."))
    } else if name.len() > MAX_NAME_LEN {
        Err(rt_err(format!("Collision group name length cannot exceed {MAX_NAME_LEN} chars")))
    } else {
        Ok(())
    }
}

pub fn call(lua: &Lua, name: &str, this: Ref, class: &str, args: &MultiValue) -> Option<mlua::Result<MultiValue>> {
    let is_ps = class == "PhysicsService";
    let is_wr = doc::is_a(class, "WorldRoot");
    if !is_ps && !is_wr {
        return None;
    }
    Some(match name {
        "GetMaxCollisionGroups" => one(Value::Number(MAX_GROUPS as f64)),
        "GetRegisteredCollisionGroups" => {
            let owner = owner_of(class, this);
            read_reg(lua, owner, |r| r.list(lua, false))
                .and_then(|res| res)
                .and_then(|t| one(Value::Table(t)))
        }
        "GetCollisionGroups" if is_ps => {
            read_reg(lua, Owner::Shared, |r| r.list(lua, true))
                .and_then(|res| res)
                .and_then(|t| one(Value::Table(t)))
        }
        "IsCollisionGroupRegistered" => (|| {
            let group = name_arg(lua, args, 1)?;
            let owner = owner_of(class, this);
            let has = read_reg(lua, owner, |r| r.id(&group).is_some())?;
            one(Value::Boolean(has))
        })(),
        "CollisionGroupsAreCollidable" => (|| {
            let second = name_arg(lua, args, 2)?;
            let first = name_arg(lua, args, 1)?;
            let owner = owner_of(class, this);
            let on = read_reg(lua, owner, |r| match (r.id(&first), r.id(&second)) {
                (Some(a), Some(b)) => r.masks[a] & (1u32 << b) != 0,
                _ => true,
            })?;
            one(Value::Boolean(on))
        })(),
        "GetCollisionGroupId" if is_ps => (|| {
            let group = name_arg(lua, args, 1)?;
            let id = read_reg(lua, Owner::Shared, |r| r.id(&group))?;
            match id {
                Some(i) => one(Value::Number(i as f64)),
                None => Err(rt_err("Collision group not found.")),
            }
        })(),
        "GetCollisionGroupName" if is_ps => (|| {
            warn_once(lua, WARN_GET_NAME, "GetCollisionGroupName", "")?;
            let Some(id) = id_arg(lua, args, 1)? else {
                return Err(rt_err("The Collision group Id must be between 0 and 32"));
            };
            let bytes = read_reg(lua, Owner::Shared, |r| r.names[id].clone().unwrap_or_default())?;
            one(Value::String(lua.create_string(&bytes)?))
        })(),
        "RegisterCollisionGroup" => (|| {
            let group = name_arg(lua, args, 1)?;
            let owner = owner_of(class, this);
            check_server_only(lua, owner)?;
            check_name(&group)?;
            write_reg(lua, owner, |r| {
                if r.full() {
                    return Err(rt_err("Cannot register more than 32 collision groups in this world."));
                }
                if r.id(&group).is_none() {
                    r.add(&group);
                }
                Ok(())
            })?;
            none()
        })(),
        "CreateCollisionGroup" if is_ps => (|| {
            warn_once(lua, WARN_CREATE, "CreateCollisionGroup", "RegisterCollisionGroup")?;
            let group = name_arg(lua, args, 1)?;
            check_name(&group)?;
            check_server_only(lua, Owner::Shared)?;
            let id = write_reg(lua, Owner::Shared, |r| {
                if r.full() {
                    return Err(rt_err("Cannot register more than 32 collision groups."));
                }
                if r.id(&group).is_some() {
                    return Err(rt_err("Could not register collision group, the name already exists."));
                }
                Ok(r.add(&group))
            })?;
            one(Value::Number(id as f64))
        })(),
        "UnregisterCollisionGroup" => (|| {
            let group = name_arg(lua, args, 1)?;
            let owner = owner_of(class, this);
            check_server_only(lua, owner)?;
            check_name(&group)?;
            write_reg(lua, owner, |r| {
                if let Some(id) = r.id(&group) {
                    r.remove(id);
                }
                Ok(())
            })?;
            none()
        })(),
        "RemoveCollisionGroup" if is_ps => (|| {
            let group = name_arg(lua, args, 1)?;
            check_name(&group)?;
            check_server_only(lua, Owner::Shared)?;
            write_reg(lua, Owner::Shared, |r| {
                if let Some(id) = r.id(&group) {
                    r.remove(id);
                }
                Ok(())
            })?;
            none()
        })(),
        "RenameCollisionGroup" => (|| {
            let to = name_arg(lua, args, 2)?;
            let from = name_arg(lua, args, 1)?;
            let owner = owner_of(class, this);
            check_server_only(lua, owner)?;
            check_name(&from)?;
            check_name(&to)?;
            write_reg(lua, owner, |r| {
                if let (Some(id), None) = (r.id(&from), r.id(&to)) {
                    r.names[id] = Some(to.clone());
                }
                Ok(())
            })?;
            none()
        })(),
        "CollisionGroupSetCollidable" => (|| {
            let on = bool_arg(args, 3)?;
            let second = name_arg(lua, args, 2)?;
            let first = name_arg(lua, args, 1)?;
            let owner = owner_of(class, this);
            check_server_only(lua, owner)?;
            write_reg(lua, owner, |r| {
                let (Some(a), Some(b)) = (r.id(&first), r.id(&second)) else {
                    return Err(rt_err("Both collision groups must be registered."));
                };
                r.set_collidable(a, b, on);
                Ok(())
            })?;
            none()
        })(),
        "CollisionGroupContainsPart" if is_ps => (|| {
            let part = instance_arg(args, 2)?;
            let group = name_arg(lua, args, 1)?;
            let w = world(lua)?;
            let d = w.d();
            let Some(part) = part.filter(|&p| d.class_of(p).is_some_and(|c| doc::is_a(&c, "BasePart"))) else {
                return Err(rt_err("Parameter 2 must be BasePart in CollisionGroupContainsPart."));
            };
            let held = match d.prop(part, "CollisionGroup") {
                Some(Variant::String(s)) => s.as_bytes() == group.as_slice(),
                _ => DEFAULT.as_bytes() == group.as_slice(),
            };
            one(Value::Boolean(held))
        })(),
        "SetPartCollisionGroup" if is_ps => (|| {
            warn_once(lua, WARN_SET_PART, "SetPartCollisionGroup", "BasePart.CollisionGroup")?;
            let group = name_arg(lua, args, 2)?;
            let part = instance_arg(args, 1)?;
            let is_part = {
                let w = world(lua)?;
                part.is_some_and(|p| w.d().class_of(p).is_some_and(|c| doc::is_a(&c, "BasePart")))
            };
            let Some(part) = part.filter(|_| is_part) else {
                return Err(rt_err("Parameter 1 must be BasePart in SetPartCollisionGroup."));
            };
            let s = String::from_utf8_lossy(&group).into_owned();
            if !s.is_empty() {
                let mut w = world(lua)?;
                if let Some(inst) = w.dm().dom.get_by_ref_mut(part) {
                    inst.properties.insert(ustr("CollisionGroup"), Variant::String(s));
                }
                w.dm().mark_prop(part, ustr("CollisionGroup"));
                w.record(RepOp::Prop(part, "CollisionGroup".into()));
            }
            none()
        })(),
        _ => return None,
    })
}
