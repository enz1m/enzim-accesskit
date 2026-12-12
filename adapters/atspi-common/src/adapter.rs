// Modified by enzUI contributors. See FORK.md.
// Copyright 2022 The AccessKit Authors. All rights reserved.
// Licensed under the Apache License, Version 2.0 (found in
// the LICENSE-APACHE file) or the MIT license (found in
// the LICENSE-MIT file), at your option.

// Derived from Chromium's accessibility abstraction.
// Copyright 2017 The Chromium Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE.chromium file.

use crate::{
    AdapterCallback, CacheEvent, DocumentEvent, Event, ObjectEvent, WindowEvent,
    context::{ActionHandlerNoMut, ActionHandlerWrapper, AppContext, Context},
    filters::filter,
    node::{NodeIdOrRoot, NodeWrapper, PlatformNode, PlatformRoot},
    util::WindowBounds,
};
use accesskit::{ActionHandler, Role, TreeUpdate};
use accesskit_consumer::{FilterResult, FullNodeId, NodeRef, Tree, TreeChangeHandler, TreeState};
use atspi_common::{InterfaceSet, Politeness, State};
use std::fmt::{Debug, Formatter};
use std::{
    collections::HashSet,
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
};

fn interface_roster(root: NodeRef<'_>) -> Vec<(FullNodeId, InterfaceSet)> {
    fn visit(node: NodeRef<'_>, output: &mut Vec<(FullNodeId, InterfaceSet)>) {
        output.push((node.id(), NodeWrapper(&node).interfaces()));
        for child in node.filtered_children(&filter) {
            visit(child, output);
        }
    }
    let mut output = Vec::new();
    visit(root, &mut output);
    output
}

struct AdapterChangeHandler<'a> {
    adapter: &'a Adapter,
    added_nodes: HashSet<FullNodeId>,
    removed_nodes: HashSet<FullNodeId>,
    checked_text_change: HashSet<FullNodeId>,
    selection_changed: HashSet<FullNodeId>,
}

impl<'a> AdapterChangeHandler<'a> {
    fn new(adapter: &'a Adapter) -> Self {
        Self {
            adapter,
            added_nodes: HashSet::new(),
            removed_nodes: HashSet::new(),
            checked_text_change: HashSet::new(),
            selection_changed: HashSet::new(),
        }
    }

    fn add_node(&mut self, node: &NodeRef) {
        let id = node.id();
        if self.added_nodes.contains(&id) {
            return;
        }
        self.added_nodes.insert(id);

        let role = node.role();
        let is_root = node.is_root();
        let wrapper = NodeWrapper(node);
        let interfaces = wrapper.interfaces();
        self.adapter.register_interfaces(node.id(), interfaces);
        self.adapter.emit_cache_added(node.id());
        if is_root && role == Role::Window {
            let adapter_index = self
                .adapter
                .context
                .read_app_context()
                .adapter_index(self.adapter.id)
                .unwrap();
            self.adapter.window_created(adapter_index, node.id());
        }

        let live = wrapper.live();
        if live != Politeness::None {
            if let Some(name) = wrapper.name() {
                self.adapter
                    .emit_object_event(node.id(), ObjectEvent::Announcement(name, live));
            }
        }
        if let Some(true) = node.is_selected() {
            self.enqueue_selection_changed_if_needed(node);
        }
    }

    fn add_subtree(&mut self, node: &NodeRef) {
        self.add_node(node);
        for child in node.filtered_children(&filter) {
            self.add_subtree(&child);
        }
    }

    fn remove_node(&mut self, node: &NodeRef) {
        let id = node.id();
        if self.removed_nodes.contains(&id) {
            return;
        }
        self.removed_nodes.insert(id);

        let role = node.role();
        let is_root = node.is_root();
        let wrapper = NodeWrapper(node);
        if is_root && role == Role::Window {
            self.adapter.window_destroyed(node.id());
        }
        self.adapter
            .emit_object_event(node.id(), ObjectEvent::StateChanged(State::Defunct, true));
        self.adapter.emit_cache_removed(node.id());
        self.adapter
            .unregister_interfaces(node.id(), wrapper.interfaces());
        if let Some(true) = node.is_selected() {
            self.enqueue_selection_changed_if_needed(node);
        }
    }

    fn remove_subtree(&mut self, node: &NodeRef) {
        for child in node.filtered_children(&filter) {
            self.remove_subtree(&child);
        }
        self.remove_node(node);
    }

    fn emit_text_change_if_needed_parent(&mut self, old_node: &NodeRef, new_node: &NodeRef) {
        if !new_node.supports_text_ranges() || !old_node.supports_text_ranges() {
            return;
        }
        let id = new_node.id();
        if self.checked_text_change.contains(&id) {
            return;
        }
        self.checked_text_change.insert(id);
        let old_text = old_node.document_range().text();
        let new_text = new_node.document_range().text();

        let mut old_chars = old_text.chars();
        let mut new_chars = new_text.chars();
        let mut prefix_usv_count = 0;
        let mut prefix_byte_count = 0;
        loop {
            match (old_chars.next(), new_chars.next()) {
                (Some(old_char), Some(new_char)) if old_char == new_char => {
                    prefix_usv_count += 1;
                    prefix_byte_count += new_char.len_utf8();
                }
                (None, None) => return,
                _ => break,
            }
        }

        let suffix_byte_count = old_text[prefix_byte_count..]
            .chars()
            .rev()
            .zip(new_text[prefix_byte_count..].chars().rev())
            .take_while(|(old_char, new_char)| old_char == new_char)
            .fold(0, |count, (c, _)| count + c.len_utf8());

        let old_content = &old_text[prefix_byte_count..old_text.len() - suffix_byte_count];
        if let Ok(length) = old_content.chars().count().try_into() {
            if length > 0 {
                self.adapter.emit_object_event(
                    id,
                    ObjectEvent::TextRemoved {
                        start_index: prefix_usv_count,
                        length,
                        content: old_content.to_string(),
                    },
                );
            }
        }

        let new_content = &new_text[prefix_byte_count..new_text.len() - suffix_byte_count];
        if let Ok(length) = new_content.chars().count().try_into() {
            if length > 0 {
                self.adapter.emit_object_event(
                    id,
                    ObjectEvent::TextInserted {
                        start_index: prefix_usv_count,
                        length,
                        content: new_content.to_string(),
                    },
                );
            }
        }
    }

    fn emit_text_change_if_needed(&mut self, old_node: &NodeRef, new_node: &NodeRef) {
        if let Role::TextRun | Role::GenericContainer = new_node.role() {
            if let (Some(old_parent), Some(new_parent)) = (
                old_node.filtered_parent(&filter),
                new_node.filtered_parent(&filter),
            ) {
                self.emit_text_change_if_needed_parent(&old_parent, &new_parent);
            }
        } else {
            self.emit_text_change_if_needed_parent(old_node, new_node);
        }
    }

    fn emit_text_selection_change(&self, old_node: Option<&NodeRef>, new_node: &NodeRef) {
        if !new_node.supports_text_ranges() {
            return;
        }
        let Some(old_node) = old_node else {
            if let Some(selection) = new_node.text_selection() {
                if !selection.is_degenerate() {
                    self.adapter
                        .emit_object_event(new_node.id(), ObjectEvent::TextSelectionChanged);
                }
            }
            if let Some(selection_focus) = new_node.text_selection_focus() {
                if let Ok(offset) = selection_focus.to_global_usv_index().try_into() {
                    self.adapter
                        .emit_object_event(new_node.id(), ObjectEvent::CaretMoved(offset));
                }
            }
            return;
        };
        if !old_node.is_focused() || new_node.raw_text_selection() == old_node.raw_text_selection()
        {
            return;
        }

        if let Some(selection) = new_node.text_selection() {
            if !selection.is_degenerate()
                || old_node
                    .text_selection()
                    .map(|selection| !selection.is_degenerate())
                    .unwrap_or(false)
            {
                self.adapter
                    .emit_object_event(new_node.id(), ObjectEvent::TextSelectionChanged);
            }
        }

        let old_caret_position = old_node
            .raw_text_selection()
            .map(|selection| selection.focus);
        let new_caret_position = new_node
            .raw_text_selection()
            .map(|selection| selection.focus);
        if old_caret_position != new_caret_position {
            if let Some(selection_focus) = new_node.text_selection_focus() {
                if let Ok(offset) = selection_focus.to_global_usv_index().try_into() {
                    self.adapter
                        .emit_object_event(new_node.id(), ObjectEvent::CaretMoved(offset));
                }
            }
        }
    }

    fn enqueue_selection_changed_if_needed_parent(&mut self, node: NodeRef) {
        if !node.is_container_with_selectable_children() {
            return;
        }
        let id = node.id();
        if self.selection_changed.contains(&id) {
            return;
        }
        self.selection_changed.insert(id);
    }

    fn enqueue_selection_changed_if_needed(&mut self, node: &NodeRef) {
        if !node.is_item_like() {
            return;
        }
        if let Some(node) = node.selection_container(&filter) {
            self.enqueue_selection_changed_if_needed_parent(node);
        }
    }

    fn emit_selection_changed(&mut self) {
        for id in self.selection_changed.iter() {
            if self.removed_nodes.contains(id) {
                continue;
            }
            self.adapter
                .emit_object_event(*id, ObjectEvent::SelectionChanged);
        }
    }
}

impl TreeChangeHandler for AdapterChangeHandler<'_> {
    fn node_added(&mut self, node: &NodeRef) {
        if filter(node) == FilterResult::Include {
            self.add_node(node);
        }
    }

    fn node_updated(&mut self, old_node: &NodeRef, new_node: &NodeRef) {
        self.emit_text_change_if_needed(old_node, new_node);
        let filter_old = filter(old_node);
        let filter_new = filter(new_node);
        if filter_new != filter_old {
            if filter_new == FilterResult::Include {
                if filter_old == FilterResult::ExcludeSubtree {
                    self.add_subtree(new_node);
                } else {
                    self.add_node(new_node);
                }
            } else if filter_old == FilterResult::Include {
                if filter_new == FilterResult::ExcludeSubtree {
                    self.remove_subtree(old_node);
                } else {
                    self.remove_node(old_node);
                }
            }
        } else if filter_new == FilterResult::Include {
            let old_wrapper = NodeWrapper(old_node);
            let new_wrapper = NodeWrapper(new_node);
            let old_interfaces = old_wrapper.interfaces();
            let new_interfaces = new_wrapper.interfaces();
            let kept_interfaces = old_interfaces & new_interfaces;
            self.adapter
                .unregister_interfaces(new_wrapper.id(), old_interfaces ^ kept_interfaces);
            self.adapter
                .register_interfaces(new_node.id(), new_interfaces ^ kept_interfaces);
            let bounds = *self.adapter.context.read_root_window_bounds();
            new_wrapper.notify_changes(&bounds, self.adapter, &old_wrapper);
            self.emit_text_selection_change(Some(old_node), new_node);
            if new_node.is_selected() != old_node.is_selected() {
                self.enqueue_selection_changed_if_needed(new_node);
            }
        }
    }

    fn focus_moved(&mut self, old_node: Option<&NodeRef>, new_node: Option<&NodeRef>) {
        if let (None, Some(new_node)) = (old_node, new_node) {
            if let Some(root_window) = root_window(new_node.tree_state) {
                self.adapter.window_activated(&NodeWrapper(&root_window));
            }
        } else if let (Some(old_node), None) = (old_node, new_node) {
            if let Some(root_window) = root_window(old_node.tree_state) {
                self.adapter.window_deactivated(&NodeWrapper(&root_window));
            }
        }
        if let Some(node) = new_node {
            self.adapter
                .emit_object_event(node.id(), ObjectEvent::StateChanged(State::Focused, true));
            self.emit_text_selection_change(None, node);
        }
        if let Some(node) = old_node {
            self.adapter
                .emit_object_event(node.id(), ObjectEvent::StateChanged(State::Focused, false));
        }
    }

    fn node_removed(&mut self, node: &NodeRef) {
        if filter(node) == FilterResult::Include {
            self.remove_node(node);
        }
    }
}

static NEXT_ADAPTER_ID: AtomicUsize = AtomicUsize::new(0);

/// If you use this function, you must ensure that only one adapter at a time
/// has a given ID.
pub fn next_adapter_id() -> usize {
    NEXT_ADAPTER_ID.fetch_add(1, Ordering::Relaxed)
}

pub struct Adapter {
    id: usize,
    callback: Box<dyn AdapterCallback + Send + Sync>,
    context: Arc<Context>,
}

impl Debug for Adapter {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Adapter")
            .field("id", &self.id)
            .field("callback", &"AdapterCallback")
            .field("context", &self.context)
            .finish()
    }
}

impl Adapter {
    pub fn new(
        app_context: &Arc<RwLock<AppContext>>,
        callback: impl 'static + AdapterCallback + Send + Sync,
        initial_state: TreeUpdate,
        is_window_focused: bool,
        root_window_bounds: WindowBounds,
        action_handler: impl 'static + ActionHandler + Send,
    ) -> Self {
        let id = next_adapter_id();
        Self::with_id(
            id,
            app_context,
            callback,
            initial_state,
            is_window_focused,
            root_window_bounds,
            action_handler,
        )
    }

    pub fn with_id(
        id: usize,
        app_context: &Arc<RwLock<AppContext>>,
        callback: impl 'static + AdapterCallback + Send + Sync,
        initial_state: TreeUpdate,
        is_window_focused: bool,
        root_window_bounds: WindowBounds,
        action_handler: impl 'static + ActionHandler + Send,
    ) -> Self {
        Self::with_wrapped_action_handler(
            id,
            app_context,
            callback,
            initial_state,
            is_window_focused,
            root_window_bounds,
            Arc::new(ActionHandlerWrapper::new(action_handler)),
        )
    }

    /// This is an implementation detail of `accesskit_unix`, required for
    /// robust state transitions with minimal overhead.
    pub fn with_wrapped_action_handler(
        id: usize,
        app_context: &Arc<RwLock<AppContext>>,
        callback: impl 'static + AdapterCallback + Send + Sync,
        initial_state: TreeUpdate,
        is_window_focused: bool,
        root_window_bounds: WindowBounds,
        action_handler: Arc<dyn ActionHandlerNoMut + Send + Sync>,
    ) -> Self {
        let tree = Tree::new(initial_state, is_window_focused);
        let focus_id = tree.state().focus().map(|node| node.id());
        let context = Context::new(app_context, tree, action_handler, root_window_bounds);
        context.write_app_context().push_adapter(id, &context);
        let adapter = Self {
            id,
            callback: Box::new(callback),
            context,
        };
        adapter.register_tree();
        if let Some(id) = focus_id {
            adapter.emit_object_event(id, ObjectEvent::StateChanged(State::Focused, true));
        }
        adapter
    }

    fn register_tree(&self) {
        let (adapter_index, root_id, objects_to_add, announcements) = {
            let tree = self.context.read_tree();
            let tree_state = tree.state();
            let mut app_context = self.context.write_app_context();
            app_context.toolkit_name = Some(tree_state.toolkit_name().to_string());
            app_context.toolkit_version = tree_state.toolkit_version().map(|s| s.to_string());
            let adapter_index = app_context.adapter_index(self.id).unwrap();
            let root = tree_state.root();
            let root_id = root.id();
            let roster = interface_roster(root);
            // A transient window may already contain the complete message at
            // registration. Announce its explicit region once, not every child
            // inheriting its politeness or the contents of a live document.
            let announcements = roster
                .iter()
                .filter_map(|(id, _)| {
                    let node = tree_state.node_by_id(*id)?;
                    if !matches!(node.role(), Role::Status | Role::Alert | Role::ListBox)
                        || node.data().live().is_none()
                    {
                        return None;
                    }
                    let wrapper = NodeWrapper(&node);
                    let live = wrapper.live();
                    if live == Politeness::None {
                        return None;
                    }
                    let name = wrapper.name().filter(|s| !s.trim().is_empty())?;
                    Some((*id, ObjectEvent::Announcement(name, live)))
                })
                .collect::<Vec<_>>();
            (adapter_index, root_id, roster, announcements)
        };

        for (id, interfaces) in objects_to_add {
            self.register_interfaces(id, interfaces);
            if id == root_id {
                self.window_created(adapter_index, id);
            }
        }
        for (id, event) in announcements {
            self.emit_object_event(id, event);
        }
    }

    pub fn platform_node(&self, id: FullNodeId) -> PlatformNode {
        PlatformNode::new(&self.context, self.id, id)
    }

    pub fn root_id(&self) -> FullNodeId {
        self.context.read_tree().state().root_id()
    }

    pub fn platform_root(&self) -> PlatformRoot {
        PlatformRoot::new(&self.context.app_context)
    }

    fn register_interfaces(&self, id: FullNodeId, new_interfaces: InterfaceSet) {
        self.callback.register_interfaces(self, id, new_interfaces);
    }

    fn unregister_interfaces(&self, id: FullNodeId, old_interfaces: InterfaceSet) {
        self.callback
            .unregister_interfaces(self, id, old_interfaces);
    }

    pub(crate) fn emit_object_event(&self, target: FullNodeId, event: ObjectEvent) {
        let target = NodeIdOrRoot::Node(target);
        self.callback
            .emit_event(self, Event::Object { target, event });
    }

    fn emit_root_object_event(&self, event: ObjectEvent) {
        let target = NodeIdOrRoot::Root;
        self.callback
            .emit_event(self, Event::Object { target, event });
    }

    pub(crate) fn emit_document_event(&self, target: FullNodeId, event: DocumentEvent) {
        self.callback
            .emit_event(self, Event::Document { target, event });
    }

    fn emit_cache_added(&self, target: FullNodeId) {
        self.callback
            .emit_event(self, Event::Cache(CacheEvent::Added(target)));
    }

    fn emit_cache_removed(&self, target: FullNodeId) {
        self.callback
            .emit_event(self, Event::Cache(CacheEvent::Removed(target)));
    }

    pub fn set_root_window_bounds(&mut self, new_bounds: WindowBounds) {
        let mut bounds = self.context.root_window_bounds.write().unwrap();
        *bounds = new_bounds;
    }

    pub fn update(&mut self, update: TreeUpdate) {
        let mut handler = AdapterChangeHandler::new(self);
        let mut tree = self.context.tree.write().unwrap();
        tree.update_and_process_changes(update, &mut handler);
        drop(tree);
        handler.emit_selection_changed();
    }

    pub fn update_window_focus_state(&mut self, is_focused: bool) {
        let mut handler = AdapterChangeHandler::new(self);
        let mut tree = self.context.tree.write().unwrap();
        tree.update_host_focus_state_and_process_changes(is_focused, &mut handler);
    }

    fn window_created(&self, adapter_index: usize, window: FullNodeId) {
        self.emit_root_object_event(ObjectEvent::ChildAdded(adapter_index, window));
    }

    fn window_activated(&self, window: &NodeWrapper<'_>) {
        self.callback.emit_event(
            self,
            Event::Window {
                target: window.id(),
                name: window.name().unwrap_or_default(),
                event: WindowEvent::Activated,
            },
        );
        self.emit_object_event(window.id(), ObjectEvent::StateChanged(State::Active, true));
        self.emit_root_object_event(ObjectEvent::ActiveDescendantChanged(window.id()));
    }

    fn window_deactivated(&self, window: &NodeWrapper<'_>) {
        self.callback.emit_event(
            self,
            Event::Window {
                target: window.id(),
                name: window.name().unwrap_or_default(),
                event: WindowEvent::Deactivated,
            },
        );
        self.emit_object_event(window.id(), ObjectEvent::StateChanged(State::Active, false));
    }

    fn window_destroyed(&self, window: FullNodeId) {
        self.emit_root_object_event(ObjectEvent::ChildRemoved(window));
    }

    pub fn id(&self) -> usize {
        self.id
    }

    pub fn is_window_focused(&self) -> bool {
        self.context.read_tree().state().is_host_focused()
    }

    pub fn root_window_bounds(&self) -> WindowBounds {
        *self.context.read_root_window_bounds()
    }

    /// This is an implementation detail of `accesskit_unix`, required for
    /// robust state transitions with minimal overhead.
    pub fn wrapped_action_handler(&self) -> Arc<dyn ActionHandlerNoMut + Send + Sync> {
        Arc::clone(&self.context.action_handler)
    }
}

fn root_window(current_state: &TreeState) -> Option<NodeRef<'_>> {
    const WINDOW_ROLES: &[Role] = &[Role::AlertDialog, Role::Dialog, Role::Window];
    let root = current_state.root();
    if WINDOW_ROLES.contains(&root.role()) {
        Some(root)
    } else {
        None
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        let (root_id, objects) = {
            let tree = self.context.read_tree();
            (
                tree.state().root_id(),
                interface_roster(tree.state().root()),
            )
        };
        // Callbacks can query the adapter, so the tree lock must already be released.
        self.window_destroyed(root_id);
        for (id, interfaces) in objects {
            self.emit_object_event(id, ObjectEvent::StateChanged(State::Defunct, true));
            self.emit_cache_removed(id);
            self.unregister_interfaces(id, interfaces);
        }
        // AppContext also owns this context; Context::drop cannot remove that reference.
        self.context.write_app_context().remove_adapter(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::Adapter;
    use crate::{AdapterCallback, AppContext, CacheEvent, Event, InterfaceSet, WindowBounds};
    use accesskit::{
        Action, ActionHandler, ActionRequest, Node, NodeId, Role, TreeId, TreeInfo, TreeUpdate,
    };
    use accesskit_consumer::FullNodeId;
    use atspi_common::State;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum CacheOp {
        Added(FullNodeId),
        Removed(FullNodeId),
    }

    struct CapturingCallback {
        ops: Arc<Mutex<Vec<CacheOp>>>,
    }

    impl AdapterCallback for CapturingCallback {
        fn register_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
        fn unregister_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
        fn emit_event(&self, _: &Adapter, event: Event) {
            let mut ops = self.ops.lock().unwrap();
            match event {
                Event::Cache(CacheEvent::Added(id)) => ops.push(CacheOp::Added(id)),
                Event::Cache(CacheEvent::Removed(id)) => ops.push(CacheOp::Removed(id)),
                _ => {}
            }
        }
    }

    struct NoOpActionHandler;
    impl ActionHandler for NoOpActionHandler {
        fn do_action(&mut self, _request: ActionRequest) {}
    }

    fn with_children(role: Role, children: &[NodeId]) -> Node {
        let mut node = Node::new(role);
        node.set_children(children.to_vec());
        node
    }

    fn build(initial: TreeUpdate) -> (Adapter, Arc<Mutex<Vec<CacheOp>>>) {
        let ops = Arc::new(Mutex::new(Vec::new()));
        let app_context = AppContext::new(None);
        let adapter = Adapter::new(
            &app_context,
            CapturingCallback { ops: ops.clone() },
            initial,
            false,
            WindowBounds::default(),
            NoOpActionHandler,
        );
        (adapter, ops)
    }

    fn initial_tree() -> TreeUpdate {
        TreeUpdate {
            nodes: vec![
                (NodeId(0), with_children(Role::Window, &[NodeId(1)])),
                (NodeId(1), Node::new(Role::Button)),
            ],
            tree: Some(TreeInfo::new(NodeId(0))),
            tree_id: TreeId::ROOT,
            focus: NodeId(0),
        }
    }

    fn update(nodes: Vec<(NodeId, Node)>) -> TreeUpdate {
        TreeUpdate {
            nodes,
            tree: None,
            tree_id: TreeId::ROOT,
            focus: NodeId(0),
        }
    }

    #[test]
    fn no_cache_events_on_construction() {
        let (_adapter, ops) = build(initial_tree());
        assert!(ops.lock().unwrap().is_empty());
    }

    #[test]
    fn add_node_emits_one_added() {
        let (mut adapter, ops) = build(initial_tree());
        ops.lock().unwrap().clear();
        adapter.update(update(vec![
            (
                NodeId(0),
                with_children(Role::Window, &[NodeId(1), NodeId(2)]),
            ),
            (NodeId(2), Node::new(Role::Button)),
        ]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], CacheOp::Added(_)));
    }

    #[test]
    fn remove_node_emits_removed_for_same_id() {
        let (mut adapter, ops) = build(initial_tree());
        adapter.update(update(vec![
            (
                NodeId(0),
                with_children(Role::Window, &[NodeId(1), NodeId(2)]),
            ),
            (NodeId(2), Node::new(Role::Button)),
        ]));
        let added_id = match ops.lock().unwrap().as_slice() {
            [CacheOp::Added(id)] => *id,
            other => panic!("expected exactly one Added, got {other:?}"),
        };
        ops.lock().unwrap().clear();
        adapter.update(update(vec![(
            NodeId(0),
            with_children(Role::Window, &[NodeId(1)]),
        )]));
        assert_eq!(*ops.lock().unwrap(), vec![CacheOp::Removed(added_id)]);
    }

    #[test]
    fn subtree_add_emits_added_per_node() {
        let (mut adapter, ops) = build(initial_tree());
        ops.lock().unwrap().clear();
        adapter.update(update(vec![
            (
                NodeId(0),
                with_children(Role::Window, &[NodeId(1), NodeId(2)]),
            ),
            (
                NodeId(2),
                with_children(Role::Group, &[NodeId(3), NodeId(4)]),
            ),
            (NodeId(3), Node::new(Role::Button)),
            (NodeId(4), Node::new(Role::Button)),
        ]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 3);
        assert!(ops.iter().all(|op| matches!(op, CacheOp::Added(_))));
    }

    #[test]
    fn subtree_remove_emits_removed_per_node() {
        let (mut adapter, ops) = build(initial_tree());
        adapter.update(update(vec![
            (
                NodeId(0),
                with_children(Role::Window, &[NodeId(1), NodeId(2)]),
            ),
            (
                NodeId(2),
                with_children(Role::Group, &[NodeId(3), NodeId(4)]),
            ),
            (NodeId(3), Node::new(Role::Button)),
            (NodeId(4), Node::new(Role::Button)),
        ]));
        ops.lock().unwrap().clear();
        adapter.update(update(vec![(
            NodeId(0),
            with_children(Role::Window, &[NodeId(1)]),
        )]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 3);
        assert!(ops.iter().all(|op| matches!(op, CacheOp::Removed(_))));
    }

    #[test]
    fn filter_transition_into_tree_emits_added() {
        let mut hidden = Node::new(Role::Button);
        hidden.set_hidden();
        let (mut adapter, ops) = build(TreeUpdate {
            nodes: vec![
                (
                    NodeId(0),
                    with_children(Role::Window, &[NodeId(1), NodeId(2)]),
                ),
                (NodeId(1), Node::new(Role::Button)),
                (NodeId(2), hidden),
            ],
            tree: Some(TreeInfo::new(NodeId(0))),
            tree_id: TreeId::ROOT,
            focus: NodeId(0),
        });
        ops.lock().unwrap().clear();
        adapter.update(update(vec![(NodeId(2), Node::new(Role::Button))]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], CacheOp::Added(_)));
    }

    #[test]
    fn filter_transition_out_of_tree_emits_removed() {
        let (mut adapter, ops) = build(initial_tree());
        ops.lock().unwrap().clear();
        let mut hidden = Node::new(Role::Button);
        hidden.set_hidden();
        adapter.update(update(vec![(NodeId(1), hidden)]));
        let ops = ops.lock().unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], CacheOp::Removed(_)));
    }
    fn node_with_actions(role: Role, actions: &[Action]) -> Node {
        let mut node = Node::new(role);
        for action in actions {
            node.add_action(*action);
        }
        node
    }

    fn platform_child(adapter: &Adapter, index: usize) -> crate::PlatformNode {
        let root = adapter.platform_node(adapter.root_id());
        let id = root.child_at_index(index).unwrap().unwrap();
        adapter.platform_node(id)
    }

    fn tree_of(nodes: Vec<(NodeId, Node)>) -> TreeUpdate {
        let children: Vec<NodeId> = nodes.iter().map(|(id, _)| *id).collect();
        let mut all = vec![(NodeId(0), with_children(Role::Window, &children))];
        all.extend(nodes);
        TreeUpdate {
            nodes: all,
            tree: Some(TreeInfo::new(NodeId(0))),
            tree_id: TreeId::ROOT,
            focus: NodeId(0),
        }
    }

    #[test]
    fn adjustable_and_expandable_controls_expose_their_actions() {
        let mut slider = node_with_actions(Role::Slider, &[Action::Increment, Action::Decrement]);
        slider.set_numeric_value(50.0);
        let (adapter, _) = build(tree_of(vec![
            (NodeId(1), slider),
            (
                NodeId(2),
                node_with_actions(Role::DisclosureTriangle, &[Action::Click, Action::Expand]),
            ),
            (NodeId(3), Node::new(Role::Label)),
        ]));

        let slider = platform_child(&adapter, 0);
        assert!(slider.supports_action().unwrap());
        assert_eq!(slider.n_actions().unwrap(), 2);
        assert_eq!(slider.action_name(0).unwrap(), "increment");
        assert_eq!(slider.action_name(1).unwrap(), "decrement");
        assert_eq!(slider.action_name(2).unwrap(), "");

        let disclosure = platform_child(&adapter, 1);
        assert_eq!(disclosure.action_name(0).unwrap(), "click");
        assert_eq!(disclosure.action_name(1).unwrap(), "expand");

        assert!(!platform_child(&adapter, 2).supports_action().unwrap());
    }

    #[test]
    fn do_action_sends_the_indexed_action() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app_context = AppContext::new(None);
        let adapter = Adapter::new(
            &app_context,
            CapturingCallback {
                ops: Arc::new(Mutex::new(Vec::new())),
            },
            tree_of(vec![(
                NodeId(1),
                node_with_actions(Role::Slider, &[Action::Increment, Action::Decrement]),
            )]),
            false,
            WindowBounds::default(),
            RecordingActionHandler(requests.clone()),
        );
        let slider = platform_child(&adapter, 0);
        assert!(slider.do_action(1).unwrap());
        assert!(!slider.do_action(2).unwrap());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, Action::Decrement);
        assert_eq!(requests[0].target_node, NodeId(1));
    }

    struct RecordingActionHandler(Arc<Mutex<Vec<ActionRequest>>>);
    impl ActionHandler for RecordingActionHandler {
        fn do_action(&mut self, request: ActionRequest) {
            self.0.lock().unwrap().push(request);
        }
    }

    #[test]
    fn combo_box_selection_is_value_text_and_changes_emit_value_events() {
        let combo = |value: &str| {
            let mut node = Node::new(Role::ComboBox);
            node.set_label("Window material");
            node.set_value(value);
            node
        };
        let mut field = Node::new(Role::TextInput);
        field.set_value("typed");
        let events = Arc::new(Mutex::new(0));
        let app_context = AppContext::new(None);
        let mut adapter = Adapter::new(
            &app_context,
            ValueEventCounter(events.clone()),
            tree_of(vec![
                (NodeId(1), combo("Each app decides")),
                (NodeId(2), field),
            ]),
            false,
            WindowBounds::default(),
            NoOpActionHandler,
        );
        let node = platform_child(&adapter, 0);
        assert_eq!(node.name().unwrap(), "Window material");
        assert_eq!(
            node.attributes()
                .unwrap()
                .get("valuetext")
                .map(String::as_str),
            Some("Each app decides")
        );
        assert!(
            !platform_child(&adapter, 1)
                .attributes()
                .unwrap()
                .contains_key("valuetext")
        );

        adapter.update(update(vec![(NodeId(1), combo("Glass"))]));
        assert_eq!(*events.lock().unwrap(), 1);
        assert_eq!(
            platform_child(&adapter, 0)
                .attributes()
                .unwrap()
                .get("valuetext")
                .map(String::as_str),
            Some("Glass")
        );
    }

    #[test]
    fn live_attributes_follow_inheritance_and_explicit_off() {
        use accesskit::Live;

        let mut region = with_children(Role::Status, &[NodeId(2), NodeId(3)]);
        region.set_live(Live::Polite);
        let mut muted = Node::new(Role::Button);
        muted.set_live(Live::Off);
        let mut tree = tree_of(vec![(NodeId(1), region.clone())]);
        tree.nodes.push((NodeId(2), Node::new(Role::Button)));
        tree.nodes.push((NodeId(3), muted));
        let (mut adapter, _) = build(tree);
        let status = platform_child(&adapter, 0);
        let child = |index| adapter.platform_node(status.child_at_index(index).unwrap().unwrap());
        let inherited = child(0);
        let muted = child(1);
        assert_eq!(status.attributes().unwrap()["live"], "polite");
        assert!(!inherited.attributes().unwrap().contains_key("live"));
        assert_eq!(inherited.attributes().unwrap()["container-live"], "polite");
        assert_eq!(muted.attributes().unwrap()["live"], "off");
        assert!(!muted.attributes().unwrap().contains_key("container-live"));

        region.set_live(Live::Assertive);
        adapter.update(update(vec![(NodeId(1), region)]));
        assert_eq!(
            inherited.attributes().unwrap()["container-live"],
            "assertive"
        );
    }

    #[test]
    fn expansion_is_a_state_and_changes_emit_state_events() {
        let combo = |expanded: Option<bool>| {
            let mut node = Node::new(Role::ComboBox);
            node.set_label("Metered connection");
            if let Some(expanded) = expanded {
                node.set_expanded(expanded);
            }
            node
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let app_context = AppContext::new(None);
        let mut adapter = Adapter::new(
            &app_context,
            StateEventRecorder(events.clone()),
            tree_of(vec![
                (NodeId(1), combo(Some(false))),
                (NodeId(2), combo(None)),
            ]),
            false,
            WindowBounds::default(),
            NoOpActionHandler,
        );
        let collapsed = platform_child(&adapter, 0).state();
        assert!(collapsed.contains(State::Expandable));
        assert!(!collapsed.contains(State::Expanded));
        let plain = platform_child(&adapter, 1).state();
        assert!(!plain.contains(State::Expandable));
        assert!(!plain.contains(State::Expanded));

        adapter.update(update(vec![(NodeId(1), combo(Some(true)))]));
        let expanded = platform_child(&adapter, 0).state();
        assert!(expanded.contains(State::Expandable | State::Expanded));
        assert_eq!(*events.lock().unwrap(), [(State::Expanded, true)]);

        adapter.update(update(vec![(NodeId(1), combo(Some(false)))]));
        assert!(
            !platform_child(&adapter, 0)
                .state()
                .contains(State::Expanded)
        );
        assert_eq!(
            *events.lock().unwrap(),
            [(State::Expanded, true), (State::Expanded, false)]
        );
    }

    #[test]
    fn transient_regions_speak_on_registration_without_echoing_descendants() {
        use accesskit::Live;
        use atspi_common::Politeness;

        struct Recorder(Arc<Mutex<Vec<(String, Politeness)>>>);
        impl AdapterCallback for Recorder {
            fn register_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
            fn unregister_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
            fn emit_event(&self, _: &Adapter, event: Event) {
                if let Event::Object {
                    event: crate::ObjectEvent::Announcement(name, live),
                    ..
                } = event
                {
                    self.0.lock().unwrap().push((name, live));
                }
            }
        }
        let messages = Arc::new(Mutex::new(Vec::new()));
        let mut region = with_children(Role::Status, &[NodeId(5)]);
        region.set_live(Live::Polite);
        region.set_label("Downloaded");
        let mut child = Node::new(Role::Button);
        child.set_label("Dismiss");
        let mut alert = Node::new(Role::Alert);
        alert.set_live(Live::Assertive);
        alert.set_label("Disconnected");
        let mut choices = Node::new(Role::ListBox);
        choices.set_live(Live::Polite);
        choices.set_label("Text, 2 of 2");
        let mut silent = Node::new(Role::Status);
        silent.set_live(Live::Off);
        silent.set_label("History");
        let mut tree = tree_of(vec![
            (NodeId(1), region.clone()),
            (NodeId(2), alert),
            (NodeId(3), choices),
            (NodeId(4), silent),
        ]);
        tree.nodes.push((NodeId(5), child));
        let mut adapter = Adapter::new(
            &AppContext::new(None),
            Recorder(messages.clone()),
            tree,
            false,
            WindowBounds::default(),
            NoOpActionHandler,
        );
        adapter.update(update(vec![(NodeId(1), region)]));
        assert_eq!(
            *messages.lock().unwrap(),
            [
                ("Downloaded".into(), Politeness::Polite),
                ("Disconnected".into(), Politeness::Assertive),
                ("Text, 2 of 2".into(), Politeness::Polite)
            ]
        );
    }

    struct StateEventRecorder(Arc<Mutex<Vec<(State, bool)>>>);
    impl AdapterCallback for StateEventRecorder {
        fn register_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
        fn unregister_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
        fn emit_event(&self, _: &Adapter, event: Event) {
            if let Event::Object {
                event: crate::ObjectEvent::StateChanged(state, value),
                ..
            } = event
            {
                self.0.lock().unwrap().push((state, value));
            }
        }
    }

    struct ValueEventCounter(Arc<Mutex<usize>>);
    impl AdapterCallback for ValueEventCounter {
        fn register_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
        fn unregister_interfaces(&self, _: &Adapter, _: FullNodeId, _: InterfaceSet) {}
        fn emit_event(&self, _: &Adapter, event: Event) {
            if let Event::Object {
                event: crate::ObjectEvent::PropertyChanged(crate::Property::Value(_)),
                ..
            } = event
            {
                *self.0.lock().unwrap() += 1;
            }
        }
    }

    #[test]
    fn text_edits_splice_the_runs_not_a_value_prefix() {
        let mut input = Node::new(Role::MultilineTextInput);
        input.set_value("first… [truncated]");
        input.add_action(Action::SetValue);
        input.set_children(vec![NodeId(2), NodeId(3)]);
        let run = |text: &str| {
            let mut node = Node::new(Role::TextRun);
            node.set_value(text);
            node.set_character_lengths(vec![1; text.len()]);
            node
        };
        let (adapter, _) = build(TreeUpdate {
            nodes: vec![
                (NodeId(0), with_children(Role::Window, &[NodeId(1)])),
                (NodeId(1), input),
                (NodeId(2), run("first\n")),
                (NodeId(3), run("second")),
            ],
            tree: Some(TreeInfo::new(NodeId(0))),
            tree_id: TreeId::ROOT,
            focus: NodeId(0),
        });
        let input = platform_child(&adapter, 0);
        assert_eq!(input.text_contents().unwrap(), "first\nsecond");
    }
}
