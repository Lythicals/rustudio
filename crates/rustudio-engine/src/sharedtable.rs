//! SharedTable as in Studio 0.744:
//! userdata (`typeof` "SharedTable", tostring `SharedTable: 0x…`, locked
//! metatable), indexable and assignable like a table, generalized iteration
//! (`for k, v in st`), no `__namecall` (`st:f()` is the VM's "attempt to
//! call missing method 'f' of SharedTable"), no operators (the VM's
//! messages), compared by identity. The `SharedTable` global is a frozen
//! table of named C functions (new, clone, cloneAndFreeze, isFrozen, size,
//! clear, increment, update).
//!
//! Each VM has a weak userdata cache. The contents and named registry
//! live in one native store per side; no Luau value crosses a thread.
//!
//! Estimated (no Studio row): keys must be strings or numbers; functions,
//! threads and coroutines are refused as values; a plain table stored in a
//! SharedTable is copied into a new SharedTable (as `new` does); writes to
//! a frozen SharedTable fail with "attempt to modify a readonly table";
//! `increment` treats a missing value as 0 and returns the old value.

use crate::cmeta::LOCATED;
use mlua::{AnyUserData, Lua, MetaMethod, Table, UserData, UserDataMethods, Value};
#[path = "shared_store.rs"]
mod store;
#[path = "shared_origin.rs"]
mod origin;
pub(crate) use origin::prune as prune_originals;
pub(crate) use store::{Handle, Realm};
use store::{Element, Key};
use crate::runtime::{export, import, Xfer};

pub struct LSharedTable {
    handle: Handle,
}

fn err(msg: String) -> mlua::Error {
    mlua::Error::runtime(msg)
}

fn type_name(v: &Value) -> String {
    match v {
        Value::UserData(u) => crate::ltypes::userdata_type_name(u),
        Value::Integer(_) => "number".into(),
        Value::Vector(_) => "Vector3".into(),
        other => other.type_name().into(),
    }
}

/// Argument `n` as a SharedTable's element table.
fn arg(v: &Value, n: usize) -> mlua::Result<Handle> {
    if let Value::UserData(u) = v {
        if let Ok(s) = u.borrow::<LSharedTable>() {
            return Ok(s.handle.clone());
        }
    }
    let what = if v.is_nil() { "missing" } else { "invalid" };
    let got = if v.is_nil() { String::new() } else { format!(", got {}", type_name(v)) };
    Err(err(format!("{LOCATED}{what} argument #{n} (SharedTable expected{got})")))
}

fn key(k: &Value) -> mlua::Result<Key> {
    let number = |n: f64| if n.is_nan() { Err(err(format!("{LOCATED}table index is NaN"))) }
        else { Ok(Key::Number(if n == 0.0 { 0 } else { n.to_bits() })) };
    match k {
        Value::String(s) => Ok(Key::String(s.as_bytes().to_vec())),
        Value::Integer(n) => number(*n as f64),
        Value::Number(n) => number(*n),
        other => Err(err(format!("{LOCATED}invalid argument #2 (string or number expected, got {})", type_name(other)))),
    }
}

/// A value as stored: tables become SharedTables, functions and threads
/// are refused.
pub(crate) fn handle(v: &Value) -> Option<Handle> {
    v.as_userdata()?.borrow::<LSharedTable>().ok().map(|s| s.handle.clone())
}

fn realm(lua: &Lua) -> Realm {
    lua.app_data_ref::<Realm>().expect("SharedTable realm installed").clone()
}

fn store_value(lua: &Lua, v: Value, visited: &mut std::collections::HashMap<usize, Handle>) -> mlua::Result<Option<Element>> {
    match v {
        Value::Nil => Ok(None),
        Value::Table(t) => Ok(Some(Element::Child(from_table(lua, &t, visited)?.id))),
        Value::Function(_) | Value::Thread(_) => {
            Err(err(format!("{LOCATED}SharedTable cannot hold a {} value", v.type_name())))
        }
        other => match handle(&other) {
            Some(h) => Ok(Some(Element::Child(h.id))),
            None if matches!(other, Value::UserData(_) | Value::Buffer(_)) => Ok(Some(Element::Origin(origin::Origin::store(lua, other)))),
            None => match export(&other)? {
                Xfer::Nil => Ok(Some(Element::Origin(origin::Origin::store(lua, other)))),
                value => Ok(Some(Element::Value(value))),
            },
        }
    }
}

fn located(s: &str) -> mlua::Error { err(format!("{LOCATED}{s}")) }

fn set(lua: &Lua, t: &Handle, k: Value, v: Value) -> mlua::Result<()> {
    let k = key(&k)?;
    let v = store_value(lua, v, &mut Default::default())?;
    realm(lua).lock().set(t.id, k, v).map_err(located)
}

pub(crate) fn wrap(lua: &Lua, handle: Handle) -> mlua::Result<AnyUserData> {
    let cache: Table = lua.named_registry_value("rs_shared_proxies")?;
    if let Some(ud) = cache.raw_get::<Option<AnyUserData>>(handle.id)? { return Ok(ud); }
    let id = handle.id;
    let ud = lua.create_userdata(LSharedTable { handle })?;
    cache.raw_set(id, ud.clone())?;
    Ok(ud)
}

fn from_table(lua: &Lua, src: &Table, visited: &mut std::collections::HashMap<usize, Handle>) -> mlua::Result<Handle> {
    let ptr = src.to_pointer() as usize;
    if let Some(h) = visited.get(&ptr) { return Ok(h.clone()); }
    let realm = realm(lua);
    let t = realm.lock().new_table();
    visited.insert(ptr, t.clone());
    for pair in src.pairs::<Value, Value>() {
        let (k, v) = pair?;
        let k = key(&k)?;
        let v = store_value(lua, v, visited)?;
        realm.lock().set(t.id, k, v).map_err(located)?;
    }
    Ok(t)
}

fn load(lua: &Lua, value: Option<Element>) -> mlua::Result<Value> {
    match value {
        Some(Element::Value(x)) => import(lua, &x, &Some),
        Some(Element::Origin(x)) => x.load(lua),
        Some(Element::Child(id)) => {
            let h = realm(lua).lock().handle(id);
            Ok(Value::UserData(wrap(lua, h)?))
        }
        None => Ok(Value::Nil),
    }
}

impl UserData for LSharedTable {
    fn add_fields<F: mlua::UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "SharedTable");
    }

    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // A snapshot, as Studio iterates a consistent view.
        m.add_meta_method(MetaMethod::Iter, |lua, s, ()| {
            let mut items = Vec::new();
            let entries = realm(lua).lock().entries(s.handle.id);
            for (k, v) in entries {
                let k = match k {
                    Key::Number(n) => Value::Number(f64::from_bits(n)),
                    Key::String(b) => Value::String(lua.create_string(b)?),
                };
                items.push((k, load(lua, Some(v))?));
            }
            let mut i = 0usize;
            let next = lua.create_function_mut(move |_, _: mlua::MultiValue| {
                let r = items.get(i).cloned();
                i += 1;
                Ok(match r {
                    Some((k, v)) => (k, v),
                    None => (Value::Nil, Value::Nil),
                })
            })?;
            Ok((next, Value::Nil, Value::Nil))
        });
    }
}

/// The `SharedTable` global (dtmeta's constructor pass names, wraps and
/// freezes it).
pub fn install(lua: &Lua, g: &Table) -> mlua::Result<()> {
    origin::install(lua);
    if lua.app_data_ref::<Realm>().is_none() { lua.set_app_data(Realm::default()); }
    let cache = lua.create_table()?;
    let mt = lua.create_table()?;
    mt.raw_set("__mode", "v")?;
    cache.set_metatable(Some(mt))?;
    lua.set_named_registry_value("rs_shared_proxies", cache)?;
    g.set("__rs_get_shared", lua.create_function(|lua, name: mlua::LuaString| {
        let h = realm(lua).lock().get_named(name.as_bytes().to_vec());
        wrap(lua, h)
    })?)?;
    g.set("__rs_set_shared", lua.create_function(|lua, (name, value): (mlua::LuaString, Value)| {
        let id = if value.is_nil() { None } else { Some(arg(&value, 2)?.id) };
        realm(lua).lock().set_named(name.as_bytes().to_vec(), id);
        Ok(())
    })?)?;
    let st = lua.create_table()?;
    st.set(
        "new",
        lua.create_function(|lua, a: mlua::Variadic<Value>| match a.first() {
            None | Some(Value::Nil) => wrap(lua, realm(lua).lock().new_table()),
            Some(Value::Table(t)) => wrap(lua, from_table(lua, t, &mut Default::default())?),
            Some(other) => Err(err(format!("{LOCATED}invalid argument #1 (table expected, got {})", type_name(other)))),
        })?,
    )?;
    st.set(
        "clone",
        lua.create_function(|lua, (s, deep): (Value, Option<bool>)| wrap(lua, realm(lua).lock().copy(arg(&s, 1)?.id, deep.unwrap_or(false), false)))?,
    )?;
    st.set(
        "cloneAndFreeze",
        lua.create_function(|lua, (s, deep): (Value, Option<bool>)| wrap(lua, realm(lua).lock().copy(arg(&s, 1)?.id, deep.unwrap_or(false), true)))?,
    )?;
    st.set("isFrozen", lua.create_function(|lua, s: Value| Ok(realm(lua).lock().frozen(arg(&s, 1)?.id)))?)?;
    st.set(
        "size",
        lua.create_function(|lua, s: Value| Ok(realm(lua).lock().size(arg(&s, 1)?.id)))?,
    )?;
    st.set(
        "clear",
        lua.create_function(|lua, s: Value| realm(lua).lock().clear(arg(&s, 1)?.id).map_err(located))?,
    )?;
    st.set(
        "increment",
        lua.create_function(|lua, (s, k, d): (Value, Value, Value)| {
            let t = arg(&s, 1)?;
            let k = key(&k)?;
            let delta = match d {
                Value::Integer(i) => i as f64,
                Value::Number(n) => n,
                other => {
                    return Err(err(format!("{LOCATED}invalid argument #3 (number expected, got {})", type_name(&other))))
                }
            };
            let realm = realm(lua);
            let mut store = realm.lock();
            let old = match store.get(t.id, &k).1 {
                None => 0.0,
                Some(Element::Value(Xfer::Num(n))) => n,
                v => {
                    drop(store);
                    return Err(err(format!("{LOCATED}SharedTable.increment: value is a {}, not a number", type_name(&load(lua, v)?))));
                }
            };
            store.set(t.id, k, Some(Element::Value(Xfer::Num(old + delta)))).map_err(located)?;
            Ok(old)
        })?,
    )?;
    st.set(
        "update",
        lua.create_function(|lua, (s, k, f): (Value, Value, mlua::Function)| {
            let t = arg(&s, 1)?;
            let k = key(&k)?;
            let realm = realm(lua);
            loop {
                let (revision, old) = realm.lock().get(t.id, &k);
                let new: Value = f.call(load(lua, old)?)?;
                let value = store_value(lua, new, &mut Default::default())?;
                let mut store = realm.lock();
                if store.get(t.id, &k).0 == revision {
                    return store.set(t.id, k, value).map_err(located);
                }
            }
        })?,
    )?;
    g.set("SharedTable", st)?;
    Ok(())
}

/// The type's metatable as Studio's: no `__namecall`, no `__tostring`
/// (Luau's default prints `SharedTable: 0x…`), locked.
pub fn seal(lua: &Lua) -> mlua::Result<()> {
    // `(true, value)` / `(false, message)` for cmeta's unnamed C wrapper
    // (a leading LOCATED takes the caller's position).
    fn answer(lua: &Lua, r: mlua::Result<Value>) -> mlua::Result<mlua::MultiValue> {
        Ok(match r {
            Ok(v) => mlua::MultiValue::from_vec(vec![Value::Boolean(true), v]),
            Err(e) => {
                let msg = crate::dtmeta::studio_text(&e);
                mlua::MultiValue::from_vec(vec![Value::Boolean(false), Value::String(lua.create_string(msg)?)])
            }
        })
    }
    let index = lua.create_function(|lua, (s, k): (Value, Value)| {
        let r = arg(&s, 1).and_then(|t| {
            let v = realm(lua).lock().get(t.id, &key(&k)?).1;
            load(lua, v)
        });
        answer(lua, r)
    })?;
    let newindex = lua.create_function(|lua, (s, k, v): (Value, Value, Value)| {
        let r = arg(&s, 1).and_then(|t| set(lua, &t, k, v)).map(|_| Value::Nil);
        answer(lua, r)
    })?;
    let index = crate::cmeta::wrap(lua, index, true)?;
    let newindex = crate::cmeta::wrap(lua, newindex, true)?;
    let ud = wrap(lua, realm(lua).lock().new_table())?;
    unsafe {
        lua.exec_raw::<()>((ud, index, newindex), |l| {
            use mlua::ffi;
            if ffi::lua_getmetatable(l, 1) != 0 {
                ffi::lua_pushstring(l, c"__index".as_ptr());
                ffi::lua_pushvalue(l, 2);
                ffi::lua_rawset(l, -3);
                ffi::lua_pushstring(l, c"__newindex".as_ptr());
                ffi::lua_pushvalue(l, 3);
                ffi::lua_rawset(l, -3);
                for k in [c"__namecall", c"__tostring", c"__eq", c"__len"] {
                    ffi::lua_pushstring(l, k.as_ptr());
                    ffi::lua_pushnil(l);
                    ffi::lua_rawset(l, -3);
                }
                ffi::lua_pushstring(l, c"__metatable".as_ptr());
                ffi::lua_pushstring(l, c"The metatable is locked".as_ptr());
                ffi::lua_rawset(l, -3);
            }
            ffi::lua_settop(l, 0);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lua() -> Lua {
        let lua = Lua::new();
        crate::ltypes::install(&lua, &lua.globals()).unwrap();
        crate::dtmeta::install_all(&lua).unwrap();
        lua
    }

    fn run(lua: &Lua, src: &str) -> String {
        lua.load(src).set_name("=T").eval::<String>().unwrap_or_else(|e| panic!("{src}: {e}"))
    }

    /// Studio probes SharedTable create / values / read / write / namecall /
    /// operator / constructor rows.
    #[test]
    fn shape_like_studio() {
        let lua = lua();
        let got = run(&lua, r#"
            local o, other = SharedTable.new(), SharedTable.new()
            local function e(f) local ok, m = pcall(f) return tostring(ok) .. "|" .. tostring(m) end
            o.x = 1
            return table.concat({
                type(o), typeof(o), (tostring(o):gsub("%x+$", "P")), tostring(getmetatable(o)),
                tostring(o == other), o.x, tostring(o.missing),
                e(function() return o:foo() end), e(function() return o + 1 end), e(function() return #o end),
                e(function() return o < o end),
                tostring(table.isfrozen(SharedTable)), e(function() SharedTable.foo = 1 end),
                e(function() return SharedTable.new('a') end),
                debug.info(SharedTable.cloneAndFreeze, "s"), debug.info(SharedTable.cloneAndFreeze, "n"),
            }, " # ")
        "#);
        assert_eq!(
            got,
            "userdata # SharedTable # SharedTable: 0xP # The metatable is locked # false # 1 # nil # \
             false|T:8: attempt to call missing method 'foo' of SharedTable # \
             false|T:8: attempt to perform arithmetic (add) on SharedTable and number # \
             false|T:8: attempt to get length of a SharedTable value # \
             false|T:9: attempt to compare SharedTable < SharedTable # true # \
             false|T:10: attempt to modify a readonly table # \
             false|T:11: invalid argument #1 to 'new' (table expected, got string) # [C] # cloneAndFreeze"
        );
    }

    /// The library functions and iteration.
    #[test]
    fn semantics() {
        let lua = lua();
        let got = run(&lua, r#"
            local s = SharedTable.new({ a = 1, b = { c = 2 } })
            local out = {}
            out[#out + 1] = typeof(s.b) .. s.b.c
            out[#out + 1] = SharedTable.size(s)
            out[#out + 1] = SharedTable.increment(s, "a", 5) .. "," .. s.a
            SharedTable.update(s, "n", function(v) return (v or 10) + 1 end)
            out[#out + 1] = s.n
            local keys = {}
            for k, v in s do keys[#keys + 1] = k end
            table.sort(keys)
            out[#out + 1] = table.concat(keys, "")
            local f = SharedTable.cloneAndFreeze(s, true)
            out[#out + 1] = tostring(SharedTable.isFrozen(f)) .. tostring(SharedTable.isFrozen(f.b)) .. tostring(SharedTable.isFrozen(s))
            out[#out + 1] = select(2, pcall(function() f.a = 2 end))
            local c = SharedTable.clone(s)
            out[#out + 1] = tostring(rawequal(c.b, s.b)) .. tostring(rawequal(SharedTable.clone(s, true).b, s.b))
            SharedTable.clear(s)
            out[#out + 1] = SharedTable.size(s) .. "," .. SharedTable.size(c)
            out[#out + 1] = select(2, pcall(SharedTable.size, {}))
            return table.concat(out, " # ")
        "#);
        assert_eq!(
            got,
            "SharedTable2 # 2 # 1,6 # 11 # abn # truetruefalse # T:15: attempt to modify a readonly table # \
             truefalse # 0,3 # invalid argument #1 to 'size' (SharedTable expected, got table)"
        );
    }
}
