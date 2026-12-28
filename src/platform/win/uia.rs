//! UI Automation tree read with profiling and event-driven incremental caching.
//! Full reads use one cross-process `ElementFromHandleBuildCache` call; subsequent reads on an
//! unchanged structure reuse cached layout nodes and refresh only property-changed or value-bearing
//! elements via `TreeScope_Element` (`incremental: true`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use windows::core::{implement, Interface, Ref};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayCreateVector, SafeArrayDestroy, SafeArrayGetLBound,
    SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{VARIANT, VT_ARRAY, VT_I4};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
};

use crate::platform::{center_in, resolve_in, tree_row, ElementMeta, Rect, TreeRead};

#[implement(
    IUIAutomationStructureChangedEventHandler,
    IUIAutomationPropertyChangedEventHandler
)]
struct UiaEventTracker {
    structure_dirty: Arc<AtomicBool>,
    props_dirty: Arc<AtomicBool>,
    dirty_rids: Arc<Mutex<Vec<Vec<i32>>>>,
}

unsafe fn read_safearray_i32(psa: *const SAFEARRAY) -> Vec<i32> {
    if psa.is_null() {
        return Vec::new();
    }
    let Ok(lb) = SafeArrayGetLBound(psa, 1) else {
        return Vec::new();
    };
    let Ok(ub) = SafeArrayGetUBound(psa, 1) else {
        return Vec::new();
    };
    if ub < lb {
        return Vec::new();
    }
    let len = (ub - lb + 1) as usize;
    let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    if SafeArrayAccessData(psa, &mut ptr).is_err() || ptr.is_null() {
        return Vec::new();
    }
    let slice = std::slice::from_raw_parts(ptr as *const i32, len);
    let out = slice.to_vec();
    let _ = SafeArrayUnaccessData(psa);
    out
}

unsafe fn make_i32_safearray(vals: &[i32]) -> Option<*mut SAFEARRAY> {
    let psa = SafeArrayCreateVector(VT_I4, 0, vals.len() as u32);
    if psa.is_null() {
        return None;
    }
    let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    if SafeArrayAccessData(psa, &mut ptr).is_ok() && !ptr.is_null() {
        std::ptr::copy_nonoverlapping(vals.as_ptr(), ptr as *mut i32, vals.len());
        let _ = SafeArrayUnaccessData(psa);
        Some(psa)
    } else {
        let _ = SafeArrayDestroy(psa);
        None
    }
}

impl IUIAutomationStructureChangedEventHandler_Impl for UiaEventTracker_Impl {
    fn HandleStructureChangedEvent(
        &self,
        _sender: Ref<'_, IUIAutomationElement>,
        _changetype: StructureChangeType,
        _runtimeid: *const SAFEARRAY,
    ) -> windows::core::Result<()> {
        self.structure_dirty.store(true, Ordering::SeqCst);
        Ok(())
    }
}

impl IUIAutomationPropertyChangedEventHandler_Impl for UiaEventTracker_Impl {
    fn HandlePropertyChangedEvent(
        &self,
        sender: Ref<'_, IUIAutomationElement>,
        _propertyid: UIA_PROPERTY_ID,
        _newvalue: &VARIANT,
    ) -> windows::core::Result<()> {
        self.props_dirty.store(true, Ordering::SeqCst);
        if let Some(el) = sender.as_ref() {
            unsafe {
                if let Ok(psa) = el.GetRuntimeId() {
                    let rid = read_safearray_i32(psa);
                    let _ = SafeArrayDestroy(psa);
                    if !rid.is_empty() {
                        if let Ok(mut g) = self.dirty_rids.lock() {
                            if g.len() < 64 {
                                if !g.contains(&rid) {
                                    g.push(rid);
                                }
                            } else {
                                self.structure_dirty.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct CachedRow {
    el: IUIAutomationElement,
    rid: Vec<i32>,
    depth: usize,
    ct: i32,
    is_int: bool,
    offscreen: bool,
    name: String,
    value: String,
    aid: String,
    rect: Option<Rect>,
    interactive_idx: Option<usize>,
}

struct CachedWindow {
    title: String,
    rect: [i32; 4],
    max_elements: usize,
    max_depth: usize,
    truncated: bool,
    rows: Vec<CachedRow>,
    root: IUIAutomationElement,
    structure_dirty: Arc<AtomicBool>,
    props_dirty: Arc<AtomicBool>,
    dirty_rids: Arc<Mutex<Vec<Vec<i32>>>>,
    struct_handler: Option<IUIAutomationStructureChangedEventHandler>,
    prop_handler: Option<IUIAutomationPropertyChangedEventHandler>,
    mutated_hint: bool,
}

pub struct Uia {
    auto: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    elem_cache: IUIAutomationCacheRequest,
    /// live interactive elements of the last read, indexed by [N]
    elements: Vec<IUIAutomationElement>,
    /// (name, automation id, control type, bounds) per entry of `elements`, for resolving `target`
    meta: Vec<ElementMeta>,
    window_caches: HashMap<isize, CachedWindow>,
}

fn type_name(id: i32) -> &'static str {
    match id {
        50000 => "Button",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50013 => "RadioButton",
        50015 => "Slider",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50023 => "Tree",
        50024 => "TreeItem",
        50026 => "Group",
        50028 => "Table",
        50030 => "Document",
        50032 => "Window",
        50033 => "Pane",
        50037 => "TitleBar",
        _ => "Element",
    }
}

fn interactive(id: i32) -> bool {
    matches!(
        id,
        50000
            | 50002
            | 50003
            | 50004
            | 50005
            | 50007
            | 50011
            | 50013
            | 50015
            | 50019
            | 50024
            | 50030
    )
}

unsafe fn window_meta(hwnd: isize) -> (String, [i32; 4]) {
    let h = HWND(hwnd as *mut _);
    let len = GetWindowTextLengthW(h);
    let title = if len > 0 {
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(h, &mut buf) as usize;
        String::from_utf16_lossy(&buf[..n])
    } else {
        String::new()
    };
    let mut r = RECT::default();
    let _ = GetWindowRect(h, &mut r);
    (title, [r.left, r.top, r.right, r.bottom])
}

fn incremental_disabled() -> bool {
    std::env::var("FASTUSE_NO_INCREMENTAL_UIA")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

impl Uia {
    pub fn new() -> windows::core::Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let auto: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let make_req = |scope| -> windows::core::Result<IUIAutomationCacheRequest> {
                let req = auto.CreateCacheRequest()?;
                for p in [
                    UIA_NamePropertyId,
                    UIA_ControlTypePropertyId,
                    UIA_BoundingRectanglePropertyId,
                    UIA_AutomationIdPropertyId,
                    UIA_IsEnabledPropertyId,
                    UIA_IsOffscreenPropertyId,
                    UIA_ValueValuePropertyId,
                    UIA_RuntimeIdPropertyId,
                ] {
                    req.AddProperty(p)?;
                }
                req.AddPattern(UIA_ValuePatternId)?;
                req.SetTreeScope(scope)?;
                req.SetTreeFilter(&auto.ControlViewCondition()?)?;
                Ok(req)
            };
            let cache = make_req(TreeScope_Subtree)?;
            let elem_cache = make_req(TreeScope_Element)?;
            Ok(Self {
                auto,
                cache,
                elem_cache,
                elements: Vec::new(),
                meta: Vec::new(),
                window_caches: HashMap::new(),
            })
        }
    }

    pub fn element(&self, i: usize) -> Option<&IUIAutomationElement> {
        self.elements.get(i)
    }

    pub fn element_count(&self) -> usize {
        self.elements.len()
    }

    /// Screen-space center of element `i`, if it has bounds.
    pub fn center_of(&self, i: usize) -> Option<(i32, i32)> {
        center_in(&self.meta, i)
    }

    pub fn rect_of(&self, i: usize) -> Option<[i32; 4]> {
        self.meta.get(i).map(|m| m.rect)
    }

    pub fn value_of(&self, i: usize) -> Option<String> {
        let el = self.elements.get(i)?;
        unsafe {
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                if let Ok(v) = p.CurrentValue() {
                    return Some(v.to_string());
                }
            }
            if let Ok(n) = el.CurrentName() {
                return Some(n.to_string());
            }
        }
        self.meta.get(i).map(|m| m.name.clone())
    }

    /// Resolve a human target ("Go", "Button:Go", an automation id) to an index of the latest read.
    pub fn resolve_target(&self, target: &str) -> Result<usize, String> {
        resolve_in(&self.meta, target)
    }

    /// Locate a scrollable UIA container inside `hwnd` matching optional spatial `region`
    /// (`"left"`, `"sidebar"`, `"right"`, `"main"`).
    pub fn find_scrollable_in_region(
        &self,
        hwnd: isize,
        win_rect: [i32; 4],
        region: Option<&str>,
    ) -> Option<(IUIAutomationElement, [i32; 4])> {
        let [wl, wt, wr, wb] = win_rect;
        let ww = (wr - wl).max(1) as f32;
        let wh = (wb - wt).max(1) as f32;
        let reg = region.unwrap_or("active").to_ascii_lowercase();

        unsafe {
            let root = self
                .window_caches
                .get(&hwnd)
                .map(|c| c.root.clone())
                .or_else(|| self.auto.ElementFromHandle(HWND(hwnd as *mut _)).ok())?;
            let cond = self.auto.ControlViewCondition().ok()?;
            let all = root.FindAll(TreeScope_Descendants, &cond).ok()?;
            let n = all.Length().unwrap_or(0).min(240);

            let mut best: Option<(i64, IUIAutomationElement, [i32; 4])> = None;
            for idx in 0..n {
                let Ok(el) = all.GetElement(idx) else {
                    continue;
                };
                let Ok(sp) =
                    el.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                else {
                    continue;
                };
                let v_ok = sp
                    .CurrentVerticallyScrollable()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                let h_ok = sp
                    .CurrentHorizontallyScrollable()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                if !v_ok && !h_ok {
                    continue;
                }
                let Ok(rc) = el.CurrentBoundingRectangle() else {
                    continue;
                };
                let ew = rc.right - rc.left;
                let eh = rc.bottom - rc.top;
                if ew < 40 || eh < 40 {
                    continue;
                }
                let cx_rel = ((rc.left + rc.right) as f32 * 0.5 - wl as f32) / ww;
                let width_ratio = ew as f32 / ww;
                let matches_region = match reg.as_str() {
                    "left" | "sidebar" => cx_rel <= 0.45 && width_ratio <= 0.65,
                    "right" => cx_rel >= 0.55 && width_ratio <= 0.65,
                    "main" => width_ratio >= 0.42 || (cx_rel > 0.30 && cx_rel < 0.85),
                    _ => true,
                };
                if !matches_region {
                    continue;
                }
                let area = (ew as i64) * (eh as i64);
                let score = match reg.as_str() {
                    "left" | "sidebar" => {
                        area + ((1.0 - cx_rel) * 200_000.0) as i64
                            + (eh as f32 / wh * 50_000.0) as i64
                    }
                    "right" => area + (cx_rel * 200_000.0) as i64,
                    _ => area,
                };
                if best.as_ref().is_none_or(|(bs, _, _)| score > *bs) {
                    best = Some((score, el, [rc.left, rc.top, rc.right, rc.bottom]));
                }
            }
            best.map(|(_, el, r)| (el, r))
        }
    }

    pub fn mark_mutated(&mut self, hwnd: isize) {
        if let Some(c) = self.window_caches.get_mut(&hwnd) {
            c.mutated_hint = true;
        }
    }

    pub fn mark_all_mutated(&mut self) {
        for c in self.window_caches.values_mut() {
            c.mutated_hint = true;
        }
    }

    pub fn invalidate(&mut self, hwnd: isize) {
        if let Some(old) = self.window_caches.remove(&hwnd) {
            unsafe {
                if let Some(h) = old.struct_handler {
                    let _ = self.auto.RemoveStructureChangedEventHandler(&old.root, &h);
                }
                if let Some(h) = old.prop_handler {
                    let _ = self.auto.RemovePropertyChangedEventHandler(&old.root, &h);
                }
            }
        }
    }

    fn try_incremental(
        &mut self,
        hwnd: isize,
        max_elements: usize,
        max_depth: usize,
    ) -> Option<TreeRead> {
        if incremental_disabled() {
            return None;
        }
        let (cur_title, cur_rect) = unsafe { window_meta(hwnd) };
        let cached = self.window_caches.get_mut(&hwnd)?;
        if cached.max_elements != max_elements
            || cached.max_depth != max_depth
            || cached.title != cur_title
            || cached.rect != cur_rect
            || cached.structure_dirty.load(Ordering::SeqCst)
        {
            return None;
        }

        let t0 = Instant::now();
        let dirty_rids: Vec<Vec<i32>> = cached
            .dirty_rids
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        let props_dirty = cached.props_dirty.swap(false, Ordering::SeqCst);
        let mutated = std::mem::take(&mut cached.mutated_hint);

        let mut refreshed_any_ok = true;
        if !dirty_rids.is_empty() || props_dirty || mutated {
            let elem_cache = &self.elem_cache;
            for row in &mut cached.rows {
                let is_dirty = !row.rid.is_empty() && dirty_rids.iter().any(|r| r == &row.rid);
                let is_dynamic =
                    mutated && matches!(row.ct, 50004 | 50020 | 50002 | 50003 | 50013 | 50030);
                if is_dirty || is_dynamic {
                    unsafe {
                        let Ok(updated) = row.el.BuildUpdatedCache(elem_cache) else {
                            refreshed_any_ok = false;
                            break;
                        };
                        row.name = updated
                            .CachedName()
                            .map(|b| b.to_string())
                            .unwrap_or_default();
                        row.offscreen = updated
                            .CachedIsOffscreen()
                            .map(|b| b.as_bool())
                            .unwrap_or(false);
                        row.rect = updated.CachedBoundingRectangle().ok().map(|r| Rect {
                            left: r.left,
                            top: r.top,
                            right: r.right,
                            bottom: r.bottom,
                        });
                        let mut val = String::new();
                        if row.ct == 50004 || row.ct == 50030 {
                            if let Ok(p) = updated
                                .GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                            {
                                if let Ok(v) = p.CachedValue() {
                                    val = v.to_string();
                                }
                            }
                        }
                        row.value = val;
                        row.el = updated;
                    }
                }
            }
        }
        if !refreshed_any_ok {
            return None;
        }
        let build_us = t0.elapsed().as_micros();
        let t1 = Instant::now();
        self.elements.clear();
        self.meta.clear();
        let mut out = String::with_capacity(4096);
        let mut reused = 0usize;
        for row in &mut cached.rows {
            reused += 1;
            let mut idx = None;
            if row.is_int && !row.offscreen {
                let i = self.elements.len();
                self.elements.push(row.el.clone());
                let b = row.rect.unwrap_or_default();
                self.meta.push(ElementMeta {
                    name: row.name.clone(),
                    id: row.aid.clone(),
                    role: type_name(row.ct),
                    rect: [b.left, b.top, b.right, b.bottom],
                });
                idx = Some(i);
            }
            row.interactive_idx = idx;
            tree_row(
                &mut out,
                row.depth,
                idx,
                type_name(row.ct),
                &row.name,
                &row.value,
                &row.aid,
                if idx.is_some() { row.rect } else { None },
            );
        }
        out.push('\n');
        Some(TreeRead {
            text: out,
            count: cached.rows.len(),
            truncated: cached.truncated,
            build_us,
            walk_us: t1.elapsed().as_micros(),
            incremental: true,
            reused_nodes: reused,
        })
    }

    pub fn read(
        &mut self,
        hwnd: isize,
        max_elements: usize,
        max_depth: usize,
    ) -> Result<TreeRead, String> {
        if let Some(inc) = self.try_incremental(hwnd, max_elements, max_depth) {
            return Ok(inc);
        }
        self.invalidate(hwnd);
        unsafe {
            let t0 = Instant::now();
            let root = self
                .auto
                .ElementFromHandleBuildCache(HWND(hwnd as *mut _), &self.cache)
                .map_err(|e| e.to_string())?;
            let build_us = t0.elapsed().as_micros();
            let t1 = Instant::now();
            self.elements.clear();
            self.meta.clear();
            let mut out = String::with_capacity(4096);
            let mut count = 0usize;
            let mut truncated = false;
            let mut rows = Vec::with_capacity(max_elements.min(256));
            self.walk(
                &root,
                0,
                max_depth,
                max_elements,
                &mut count,
                &mut truncated,
                &mut out,
                &mut rows,
            );
            out.push('\n');
            let walk_us = t1.elapsed().as_micros();

            if !incremental_disabled() {
                let (title, rect) = window_meta(hwnd);
                let structure_dirty = Arc::new(AtomicBool::new(false));
                let props_dirty = Arc::new(AtomicBool::new(false));
                let dirty_rids = Arc::new(Mutex::new(Vec::new()));
                let tracker = UiaEventTracker {
                    structure_dirty: structure_dirty.clone(),
                    props_dirty: props_dirty.clone(),
                    dirty_rids: dirty_rids.clone(),
                };
                let struct_h: IUIAutomationStructureChangedEventHandler = tracker.into();
                let prop_h: Option<IUIAutomationPropertyChangedEventHandler> = struct_h.cast().ok();
                let s_ok = self
                    .auto
                    .AddStructureChangedEventHandler(&root, TreeScope_Subtree, None, &struct_h)
                    .is_ok();
                let mut p_ok = false;
                if let Some(ref ph) = prop_h {
                    if let Some(psa) = make_i32_safearray(&[
                        UIA_NamePropertyId.0,
                        UIA_ValueValuePropertyId.0,
                        UIA_IsOffscreenPropertyId.0,
                    ]) {
                        p_ok = self
                            .auto
                            .AddPropertyChangedEventHandler(&root, TreeScope_Subtree, None, ph, psa)
                            .is_ok();
                        let _ = SafeArrayDestroy(psa);
                    }
                }
                if s_ok && p_ok {
                    if self.window_caches.len() >= 16 {
                        if let Some(any_k) = self.window_caches.keys().next().copied() {
                            self.invalidate(any_k);
                        }
                    }
                    self.window_caches.insert(
                        hwnd,
                        CachedWindow {
                            title,
                            rect,
                            max_elements,
                            max_depth,
                            truncated,
                            rows,
                            root,
                            structure_dirty,
                            props_dirty,
                            dirty_rids,
                            struct_handler: Some(struct_h),
                            prop_handler: prop_h,
                            mutated_hint: false,
                        },
                    );
                } else {
                    if s_ok {
                        let _ = self
                            .auto
                            .RemoveStructureChangedEventHandler(&root, &struct_h);
                    }
                    if p_ok {
                        if let Some(ref ph) = prop_h {
                            let _ = self.auto.RemovePropertyChangedEventHandler(&root, ph);
                        }
                    }
                }
            }

            Ok(TreeRead {
                text: out,
                count,
                truncated,
                build_us,
                walk_us,
                incremental: false,
                reused_nodes: 0,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn walk(
        &mut self,
        el: &IUIAutomationElement,
        depth: usize,
        max_depth: usize,
        max: usize,
        count: &mut usize,
        truncated: &mut bool,
        out: &mut String,
        rows: &mut Vec<CachedRow>,
    ) {
        if *count >= max {
            *truncated = true;
            return;
        }
        let ct = el.CachedControlType().map(|c| c.0).unwrap_or(0);
        let name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
        let aid = el
            .CachedAutomationId()
            .map(|b| b.to_string())
            .unwrap_or_default();
        let offscreen = el.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
        let rect = el.CachedBoundingRectangle().ok().map(|r| Rect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        });
        let rid = el
            .GetCachedPropertyValue(UIA_RuntimeIdPropertyId)
            .ok()
            .map(|v| {
                let inner = &v.Anonymous.Anonymous;
                if inner.vt == (VT_ARRAY | VT_I4) {
                    read_safearray_i32(inner.Anonymous.parray)
                } else {
                    Vec::new()
                }
            })
            .unwrap_or_default();
        let is_int = interactive(ct);
        let mut value = String::new();
        if ct == 50004 || ct == 50030 {
            if let Ok(p) = el.GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                if let Ok(v) = p.CachedValue() {
                    value = v.to_string();
                }
            }
        }
        let kids = el.GetCachedChildren().ok();
        let n_kids = kids.as_ref().and_then(|k| k.Length().ok()).unwrap_or(0);

        if offscreen && n_kids == 0 && depth > 0 {
            return;
        }
        let is_wrapper = matches!(ct, 50025 | 50026 | 50031 | 50033 | 0)
            || type_name(ct) == "Element"
            || type_name(ct) == "Custom";
        if depth > 0
            && !is_int
            && is_wrapper
            && name.is_empty()
            && value.is_empty()
            && aid.is_empty()
        {
            if let Some(kids) = kids {
                for i in 0..n_kids {
                    if let Ok(k) = kids.GetElement(i) {
                        self.walk(&k, depth, max_depth, max, count, truncated, out, rows);
                    }
                }
            }
            return;
        }

        *count += 1;
        let mut idx = None;
        if is_int && !offscreen {
            let i = self.elements.len();
            self.elements.push(el.clone());
            let b = rect.unwrap_or_default();
            self.meta.push(ElementMeta {
                name: name.clone(),
                id: aid.clone(),
                role: type_name(ct),
                rect: [b.left, b.top, b.right, b.bottom],
            });
            idx = Some(i);
        }
        rows.push(CachedRow {
            el: el.clone(),
            rid,
            depth,
            ct,
            is_int,
            offscreen,
            name: name.clone(),
            value: value.clone(),
            aid: aid.clone(),
            rect,
            interactive_idx: idx,
        });
        tree_row(
            out,
            depth,
            idx,
            type_name(ct),
            &name,
            &value,
            &aid,
            if idx.is_some() { rect } else { None },
        );
        if depth + 1 >= max_depth {
            return;
        }
        if let Some(kids) = kids {
            for i in 0..n_kids {
                if let Ok(k) = kids.GetElement(i) {
                    self.walk(&k, depth + 1, max_depth, max, count, truncated, out, rows);
                }
            }
        }
    }
}

impl Drop for Uia {
    fn drop(&mut self) {
        let keys: Vec<isize> = self.window_caches.keys().copied().collect();
        for k in keys {
            self.invalidate(k);
        }
    }
}
