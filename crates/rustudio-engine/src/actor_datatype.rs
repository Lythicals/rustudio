//! Conversion of Roblox userdata inside a side, not network serialization.
//! Plain Rust userdata can be cloned as values. VM-backed fields must instead
//! be packed recursively or re-bound to the receiving VM's engine objects.
use super::*;
use super::actor_value::Payload;
use std::sync::Arc;
use domains::anim::anim_types::{LRotationCurveKey, LValueCurveKey};
use domains::geometry::nav::LPathWaypoint;
use domains::gui_input::path2d::LPath2DControlPoint;
use domains::services::reflect::LCaps;
use domains::web_social::studio::AdReward;
#[cfg(not(target_arch = "wasm32"))]
use domains::web_social::user::DomainUser;
use editable::LContent;

#[derive(Clone)]
pub(crate) struct Datatype(Arc<dyn Fn(&Lua) -> mlua::Result<Value> + Send + Sync>);

impl Datatype {
    pub fn unpack(&self, lua: &Lua) -> mlua::Result<Value> { (self.0)(lua) }

    fn owned<T: UserData + Clone + Send + Sync + 'static>(x: T) -> Self {
        Self(Arc::new(move |lua| lua.create_userdata(x.clone()).map(Value::UserData)))
    }

    pub(super) fn pack(u: &AnyUserData, mut pack: impl FnMut(&Value) -> mlua::Result<Payload>) -> mlua::Result<Option<Self>> {
        macro_rules! owned {
            ($($ty:ty),+) => { $(if let Ok(x) = u.borrow::<$ty>() {
                return Ok(Some(Self::owned((*x).clone())));
            })+ };
        }
        owned!(LVector2int16, LVector3int16, LRect, LRay, LRegion3, LRegion3int16,
            LNumberRange, LNumberSequenceKeypoint, LNumberSequence, LColorSequenceKeypoint,
            LColorSequence, LTweenInfo, LPhysicalProperties, LFaces, LAxes, LFont, LDateTime,
            LRandom, LFloatCurveKey, LRotationCurveKey, LPath2DControlPoint, LPathWaypoint,
            LDockWidgetPluginGuiInfo, LContent, LCaps, AdReward, LConn, domains::web_social::purchase::HandlerConnection);
        #[cfg(not(target_arch = "wasm32"))]
        owned!(DomainUser);
        let f: Arc<dyn Fn(&Lua) -> mlua::Result<Value> + Send + Sync> = if let Ok(e) = u.borrow::<LEnum>() {
            let name = e.0.clone();
            Arc::new(move |lua| enum_type_value(lua, &name))
        } else if u.is::<LEnums>() {
            Arc::new(|lua| lua.named_registry_value("rs_actor_enums"))
        } else if let Ok(q) = u.borrow::<LRaycastParams>() {
            let q = q.0.map_filter(pack)?;
            Arc::new(move |lua| Ok(Value::UserData(lua.create_userdata(LRaycastParams(q.map_filter(|x| x.unpack(lua))?))?)))
        } else if let Ok(q) = u.borrow::<LOverlapParams>() {
            let q = q.0.map_filter(pack)?;
            Arc::new(move |lua| Ok(Value::UserData(lua.create_userdata(LOverlapParams(q.map_filter(|x| x.unpack(lua))?))?)))
        } else if let Ok(hit) = u.borrow::<LRaycastResult>() {
            let LRaycastResult { instance, name, position, normal, distance, material } = hit.clone();
            let instance = pack(&instance)?;
            Arc::new(move |lua| Ok(Value::UserData(lua.create_userdata(LRaycastResult {
                instance: instance.unpack(lua)?, name: name.clone(), position, normal, distance, material: material.clone(),
            })?)))
        } else if let Ok(q) = u.borrow::<LCatalogSearchParams>() {
            let props = q.props.iter().map(|(k, v)| Ok((*k, pack(v)?))).collect::<mlua::Result<Vec<_>>>()?;
            Arc::new(move |lua| {
                let props = props.iter().map(|(k, v)| Ok((*k, v.unpack(lua)?))).collect::<mlua::Result<_>>()?;
                Ok(Value::UserData(lua.create_userdata(LCatalogSearchParams { props })?))
            })
        } else if let Ok(k) = u.borrow::<LValueCurveKey>() {
            let (time, interp, value) = (k.time, k.interp.clone(), pack(&k.value)?);
            Arc::new(move |lua| Ok(Value::UserData(lua.create_userdata(LValueCurveKey { time, interp: interp.clone(), value: value.unpack(lua)? })?)))
        } else if let Ok(s) = u.borrow::<LSignal>() {
            let r = s.data().raw_get::<LInst>("__inst")?.0;
            let name = s.data().raw_get::<String>("__name")?;
            Arc::new(move |lua| { inst_value(lua, r)?; signal(lua, r, &name) })
        } else if u.is::<domains::gui_input::LObject>() {
            Arc::new(domains::gui_input::LObject::import)
        } else { return Ok(None) };
        Ok(Some(Self(f)))
    }
}
