//! Attribute final row slots to authored children. Intrinsic probes and
//! synthetic inline groups have no independently comparable browser box.

use super::LayoutPass;
use super::LayoutTree;
use super::NodeKind;
use super::PreparedNode;
use super::PreparedUiTree;
use ratatui::layout::Size;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Trace {
    slots: HashMap<*const PreparedNode, [usize; 2]>,
}

impl Trace {
    pub(super) fn place(&mut self, child: &PreparedNode, start: usize, width: usize) {
        self.slots.insert(std::ptr::from_ref(child), [start, width]);
    }

    fn collect(
        &self,
        node: &PreparedNode,
        input: &Value,
        path: &str,
        slots: &mut BTreeMap<String, [usize; 2]>,
    ) {
        let children = match (&node.kind, input["type"].as_str()) {
            (NodeKind::Row { children, .. }, Some("row" | "box"))
            | (NodeKind::Col { children, .. }, Some("col" | "box")) => children,
            _ => return,
        };
        let Some(authored) = input["children"].as_array() else {
            return;
        };
        // Preparation can drop empty items or combine adjacent fragments.
        // Do not guess paths from the surviving text in those cases.
        if children.len() != authored.len() {
            return;
        }
        for (index, (child, value)) in children.iter().zip(authored).enumerate() {
            if !value.is_object() {
                continue;
            }
            let id = format!("{path}/{index}");
            if let Some(slot) = self.slots.get(&std::ptr::from_ref(child)) {
                slots.insert(id.clone(), *slot);
            }
            self.collect(child, value, &id, slots);
        }
    }
}

impl PreparedUiTree {
    pub(in crate::ui_tree) fn traced_layout(
        &self,
        bounds: Size,
        input: &Value,
    ) -> (LayoutTree, BTreeMap<String, [usize; 2]>) {
        let pass = LayoutPass::default();
        let layout = self.layout_with_pass(bounds, &pass);
        let mut slots = BTreeMap::new();
        if let Some(root) = self.root.as_deref() {
            pass.trace
                .into_inner()
                .collect(root, input, "0", &mut slots);
        }
        (layout, slots)
    }
}
