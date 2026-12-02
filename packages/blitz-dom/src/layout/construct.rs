use blitz_traits::node_id::NodeId;
use core::str;
use std::sync::Arc;

use markup5ever::{QualName, local_name};
use parley::{
    FontContext, InlineBox, InlineBoxKind, LayoutContext, StyleProperty, TreeBuilder,
    WhiteSpaceCollapse,
};
use style::{
    computed_values::position::T as PositionProperty,
    data::ElementData as StyloElementData,
    shared_lock::StylesheetGuards,
    values::{
        computed::{Content, ContentItem, Display, Float, RubyPosition},
        specified::box_::{DisplayInside, DisplayOutside},
    },
};
use thin_vec::ThinVec;

use crate::{
    BaseDocument, ElementData, Node, NodeData,
    layout::damage::{
        CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC, sort_layout_children_by_order,
    },
    node::{
        ListItemLayout, ListItemLayoutPosition, Marker, NodeFlags, NodeKind, RubyPair, RubySide,
        SpecialElementData, TextBrush, TextInputData, TextLayout,
    },
    qual_name, stylo_to_parley,
    traversal::{iter_children, iter_children_and_pseudos},
};

use super::{
    damage::ALL_DAMAGE,
    list::{BULLET_FONT_FAMILY, collect_list_item_children},
    replaced::is_inline_box_element,
    table::build_table_context,
    text_transform::{CaseTransform, TextTransformer},
};

const DUMMY_NAME: QualName = qual_name!("div", html);

#[derive(Clone)]
pub(crate) struct ConstructionTask {
    pub(crate) node_id: NodeId,
    pub(crate) data: ConstructionTaskData,
}

pub(crate) struct ConstructionTaskResult {
    pub(crate) node_id: NodeId,
    pub(crate) data: ConstructionTaskResultData,
}

#[derive(Clone)]
pub(crate) enum ConstructionTaskData {
    InlineLayout(Box<TextLayout>),
}

pub(crate) enum ConstructionTaskResultData {
    InlineLayout(Box<TextLayout>),
}

/// Accumulator threaded through layout-child collection.
///
/// `children` is the list of layout children being built up, and
/// `anonymous_block_id` is the currently-open anonymous block container (if
/// any) that wrapping children are being appended to.
#[derive(Default)]
pub(crate) struct LayoutChildren {
    pub(crate) children: ThinVec<NodeId>,
    pub(crate) anonymous_block_id: Option<NodeId>,
    /// All anonymous blocks created while collecting these layout children.
    ///
    /// These are recorded on the container node so they can be deallocated the
    /// next time it is reconstructed.
    pub(crate) anonymous_blocks: ThinVec<NodeId>,
}

impl LayoutChildren {
    /// Append a single layout child.
    fn push(&mut self, child_id: NodeId, doc: &mut BaseDocument) {
        self.maybe_push_anon_block(doc);
        self.children.push(child_id);
    }

    /// Append all layout children in `slice`.
    fn extend(&mut self, slice: &[NodeId], doc: &mut BaseDocument) {
        self.maybe_push_anon_block(doc);
        self.children.extend_from_slice(slice);
    }

    fn maybe_push_anon_block(&mut self, doc: &mut BaseDocument) {
        fn block_is_only_whitespace(doc: &BaseDocument, node_id: NodeId) -> bool {
            for child_id in doc.nodes[node_id].children.iter().copied() {
                let child = &doc.nodes[child_id];
                if !child.is_collapsible_whitespace_node() {
                    return false;
                }
            }

            true
        }

        // If anonymous block node only contains whitespace then delete it
        if let Some(anon_id) = self.anonymous_block_id {
            if block_is_only_whitespace(doc, anon_id) {
                // Remove by identity, not pop(): hoisted display:contents
                // children may have been pushed after the anon block.
                if let Some(pos) = self.children.iter().rposition(|id| *id == anon_id) {
                    self.children.remove(pos);
                }
                self.anonymous_blocks.retain(|id| *id != anon_id);
                doc.remove_node_from_tree(anon_id);
            }
        }

        self.anonymous_block_id = None;
    }

    fn push_wrapped(
        &mut self,
        container_node_id: NodeId,
        child_id: NodeId,
        doc: &mut BaseDocument,
    ) {
        if self.anonymous_block_id.is_none() {
            self.create_anonymous_block(container_node_id, doc);
        }
        doc.nodes[self.anonymous_block_id.unwrap()]
            .children
            .push(child_id);
    }

    fn create_anonymous_block(&mut self, container_node_id: NodeId, doc: &mut BaseDocument) {
        let node_id = create_anonymous_block_node(doc, container_node_id);

        self.children.push(node_id);
        self.anonymous_block_id = Some(node_id);
        self.anonymous_blocks.push(node_id);
    }
}

pub(crate) fn create_anonymous_block_node(
    doc: &mut BaseDocument,
    container_node_id: NodeId,
) -> NodeId {
    use style::selector_parser::PseudoElement;

    let node_id = doc.create_node(NodeData::AnonymousBlock(Box::new(ElementData::new(
        DUMMY_NAME,
        Vec::new(),
    ))));

    let parent_style = doc.nodes[container_node_id].primary_styles().unwrap();
    let read_guard = doc.guard.read();
    let guards = StylesheetGuards::same(&read_guard);
    let style = doc.stylist.style_for_anonymous::<&Node>(
        &guards,
        &PseudoElement::ServoAnonymousBox,
        &parent_style,
    );
    let mut stylo_element_data = StyloElementData {
        damage: ALL_DAMAGE,
        ..Default::default()
    };
    drop(parent_style);

    stylo_element_data.styles.primary = Some(style);
    stylo_element_data.set_restyled();

    *doc.nodes[node_id]
        .stylo_element_data_mut()
        .ensure_init_mut() = stylo_element_data;

    if doc.nodes[container_node_id]
        .flags
        .contains(NodeFlags::IS_IN_DOCUMENT)
    {
        doc.nodes[node_id].flags.insert(NodeFlags::IS_IN_DOCUMENT);
    }
    doc.nodes[node_id].parent = Some(container_node_id);
    doc.nodes[node_id]
        .layout_parent
        .set(Some(container_node_id));
    doc.nodes[container_node_id].anonymous_blocks.push(node_id);
    node_id
}

fn push_children_and_pseudos(layout_children: &mut ThinVec<NodeId>, node: &Node) {
    if let Some(before) = node.before() {
        layout_children.push(before);
    }
    layout_children.extend(node.children.iter().copied().filter(|child_id| {
        let child_node = node.with(*child_id);
        child_node.data.kind() != NodeKind::Comment
    }));
    if let Some(after) = node.after() {
        layout_children.push(after);
    }
}

/// Wrapping policy of the nearest non-contents ancestor container. Children
/// hoisted out of display:contents nodes must be wrapped in anonymous blocks
/// exactly as if they were direct children of that container: without this,
/// a bare text node could end up as the layout child of a block/flex/grid
/// container, which cannot be laid out (text nodes carry no style).
#[derive(Copy, Clone)]
struct WrapContext {
    /// The container whose style anonymous blocks inherit from.
    container_node_id: NodeId,
    needs_wrap: fn(NodeKind, DisplayOutside) -> bool,
}

fn block_item_needs_wrap(child_node_kind: NodeKind, display_outside: DisplayOutside) -> bool {
    child_node_kind == NodeKind::Text || display_outside == DisplayOutside::Inline
}

/// Used for flex/grid containers, and for flow containers whose in-flow
/// children are all out-of-flow (where inline elements are pushed raw, but
/// bare text still cannot be laid out directly).
fn text_item_needs_wrap(child_node_kind: NodeKind, _display_outside: DisplayOutside) -> bool {
    child_node_kind == NodeKind::Text
}

/// Push a single hoisted child, recursing through display:contents nodes and
/// wrapping text/inline children per the ancestor container's `WrapContext`.
fn push_hoisted_child(
    doc: &mut BaseDocument,
    child_id: NodeId,
    out: &mut LayoutChildren,
    wrap: Option<WrapContext>,
) {
    let child = &doc.nodes[child_id];
    let child_display = child.display_style().unwrap_or(Display::inline());
    if matches!(child_display.inside(), DisplayInside::Contents) {
        collect_layout_children_with_wrap(doc, child_id, out, wrap);
        return;
    }
    if let Some(wrap_ctx) = wrap {
        let child_node_kind = child.data.kind();
        let display_outside = if child.is_or_contains_block() {
            DisplayOutside::Block
        } else {
            child_display.outside()
        };
        if (wrap_ctx.needs_wrap)(child_node_kind, display_outside) {
            out.push_wrapped(wrap_ctx.container_node_id, child_id, doc);
            return;
        }
    }
    out.push(child_id, doc);
}

/// Push the container's children (and ::before/::after pseudos) as layout
/// children, hoisting transparently through display:contents nodes and
/// filtering out comments and whitespace.
fn push_hoisted_children_and_pseudos(
    doc: &mut BaseDocument,
    container_node_id: NodeId,
    out: &mut LayoutChildren,
    wrap: Option<WrapContext>,
) {
    if let Some(before) = doc.nodes[container_node_id].before() {
        push_hoisted_child(doc, before, out, wrap);
    }
    // Take children array from node to avoid borrow checker issues.
    let children = std::mem::take(&mut doc.nodes[container_node_id].children);
    for child_id in children.iter().copied() {
        let child = &doc.nodes[child_id];
        if child.data.kind() == NodeKind::Comment || child.is_collapsible_whitespace_node() {
            continue;
        }
        push_hoisted_child(doc, child_id, out, wrap);
    }
    doc.nodes[container_node_id].children = children;
    if let Some(after) = doc.nodes[container_node_id].after() {
        push_hoisted_child(doc, after, out, wrap);
    }
}

fn push_non_whitespace_children_and_pseudos(layout_children: &mut ThinVec<NodeId>, node: &Node) {
    if let Some(before) = node.before() {
        layout_children.push(before);
    }
    layout_children.extend(node.children.iter().copied().filter(|child_id| {
        let child_node = node.with(*child_id);
        !child_node.is_whitespace_node() && child_node.data.kind() != NodeKind::Comment
    }));
    if let Some(after) = node.after() {
        layout_children.push(after);
    }
}

/// Result of classifying the in-flow children of a flow container as
/// all-block, all-inline and/or all-out-of-flow.
struct FlowClassification {
    all_block: bool,
    all_inline: bool,
    all_out_of_flow: bool,
    has_contents: bool,
}

impl Default for FlowClassification {
    fn default() -> Self {
        Self {
            all_block: true,
            all_inline: true,
            all_out_of_flow: true,
            has_contents: false,
        }
    }
}

/// Classify a flow container's children (including its ::before/::after
/// pseudo-elements) for inline-vs-block layout, recursing transparently
/// through display:contents nodes (whose children participate in the
/// container's formatting context).
fn classify_flow_children(
    doc: &BaseDocument,
    container_node_id: NodeId,
    classification: &mut FlowClassification,
) {
    let node = &doc.nodes[container_node_id];
    // ::before/::after pseudos with display:contents are transparent for box
    // generation, so their children (e.g. generated text) participate in the
    // container's formatting context and vote in the classification. Pseudos
    // with any other display value generate their own box, which every
    // construction arm already pushes explicitly, so they cast no vote.
    let pseudo_ids = node
        .before()
        .into_iter()
        .chain(node.after())
        .filter(|pe_id| {
            let display = doc.nodes[*pe_id]
                .display_style()
                .unwrap_or(Display::inline());
            matches!(display.inside(), DisplayInside::Contents)
        });
    let child_ids = node.children.iter().copied().chain(pseudo_ids);
    for child_id in child_ids {
        let child = &doc.nodes[child_id];

        // Comment nodes generate no boxes and must not affect the
        // inline-vs-block classification: an unstyled comment would
        // default to display:inline below and force an inline
        // formatting context on the container, swallowing element
        // siblings into the inline layout (zero-sizing any
        // out-of-flow ones).
        if child.data.kind() == NodeKind::Comment {
            continue;
        }

        // Unwraps on Text and SVG nodes
        let style = child.primary_styles();
        let style = style.as_ref();
        let display = child.display_style().unwrap_or(Display::inline());
        if matches!(display.inside(), DisplayInside::Contents) {
            // Transparent for box generation: the contents node casts
            // no vote itself — its children decide.
            classification.has_contents = true;
            classify_flow_children(doc, child_id, classification);
        } else if matches!(display.inside(), DisplayInside::None) {
            // display:none children generate no boxes and cast no vote.
            continue;
        } else {
            let position = style
                .map(|s| s.clone_position())
                .unwrap_or(PositionProperty::Static);
            let float = style.map(|s| s.clone_float()).unwrap_or(Float::None);

            // Ignore nodes whose whitespace is entirely collapsed away
            if child.is_collapsible_whitespace_node() {
                continue;
            }

            // display:none children generate no boxes and cast no vote
            if matches!(display.outside(), DisplayOutside::None) {
                continue;
            }

            let is_in_flow = matches!(
                position,
                PositionProperty::Static | PositionProperty::Relative | PositionProperty::Sticky
            ) && matches!(float, Float::None);

            if !is_in_flow {
                continue;
            }

            classification.all_out_of_flow = false;
            match display.outside() {
                DisplayOutside::None => {}
                DisplayOutside::Block
                | DisplayOutside::TableCaption
                | DisplayOutside::InternalTable => classification.all_inline = false,
                DisplayOutside::Inline => {
                    classification.all_block = false;

                    // We need the "complex" tree fixing when an inline contains a block
                    if child.is_or_contains_block() {
                        classification.all_inline = false;
                    }
                }
            }
        }
    }
}

pub(crate) fn collect_layout_children(
    doc: &mut BaseDocument,
    container_node_id: NodeId,
    out: &mut LayoutChildren,
) {
    collect_layout_children_with_wrap(doc, container_node_id, out, None)
}

fn collect_layout_children_with_wrap(
    doc: &mut BaseDocument,
    container_node_id: NodeId,
    out: &mut LayoutChildren,
    wrap: Option<WrapContext>,
) {
    // Record the `display` the box is being constructed with
    if let Some(display) = doc.nodes[container_node_id].display_style() {
        *doc.nodes[container_node_id].display_constructed_as_mut() = display;
    }

    // Reset construction flags
    // TODO: make incremental and only remove this if the element is no longer an inline root
    doc.nodes[container_node_id]
        .flags
        .reset_construction_flags();
    if let Some(element_data) = doc.nodes[container_node_id].element_data_mut() {
        element_data.take_inline_layout();
    }

    flush_pseudo_elements(doc, container_node_id);

    if let Some(el) = doc.nodes[container_node_id].data.downcast_element() {
        // Handle text inputs
        let tag_name = el.name.local.as_ref();
        if matches!(tag_name, "input" | "textarea") {
            let type_attr: Option<&str> = doc.nodes[container_node_id]
                .data
                .downcast_element()
                .and_then(|el| el.attr(local_name!("type")));
            if tag_name == "textarea" {
                create_text_editor(doc, container_node_id, true);
                return;
            } else if matches!(
                type_attr,
                None | Some("text" | "password" | "email" | "number" | "search" | "tel" | "url")
            ) {
                create_text_editor(doc, container_node_id, false);
                return;
            } else if matches!(type_attr, Some("checkbox" | "radio")) {
                create_checkbox_input(doc, container_node_id);
                return;
            }
        }

        #[cfg(feature = "svg")]
        if matches!(tag_name, "svg") {
            let outer_html = doc.get_node(container_node_id).unwrap().svg_source();

            // Remove contruction damage from subtree
            doc.iter_subtree_mut(container_node_id, |id: NodeId, doc: &mut BaseDocument| {
                doc.nodes[id].remove_damage(CONSTRUCT_BOX | CONSTRUCT_DESCENDENT | CONSTRUCT_FC);
            });

            let resources_dir = crate::util::svg_resources_dir(doc.url());
            match crate::util::parse_svg_image_with_resources(outer_html.as_bytes(), resources_dir) {
                Ok(svg) => {
                    doc.get_node_mut(container_node_id)
                        .unwrap()
                        .element_data_mut()
                        .unwrap()
                        .special_data =
                        SpecialElementData::Image(Box::new(crate::node::ImageData::Svg(svg)));
                }
                Err(err) => {
                    #[cfg(feature = "tracing")]
                    tracing::warn!(
                        node_id = ?container_node_id,
                        html = outer_html,
                        error = ?err,
                        "SVG parse failed",
                    );
                    #[cfg(not(feature = "tracing"))]
                    let _ = err;
                }
            };
            return;
        }

        //Only ol tags have start and reversed attributes
        //
        // `start` is a valid integer and may be zero or negative (`<ol start="-2">` numbers its
        // items from minus two), so the ordinal is signed: reading it as a `usize` and taking
        // one off made `<ol start="0">` an underflow, which is a panic in debug builds.
        let (mut index, reversed) = if tag_name == "ol" {
            (
                el.attr_parsed(local_name!("start"))
                    .map(|start: i64| start.saturating_sub(1))
                    .unwrap_or(0),
                el.attr_parsed(local_name!("reversed")).unwrap_or(false),
            )
        } else {
            (0, false)
        };
        collect_list_item_children(doc, &mut index, reversed, container_node_id);
    }

    // Skip further construction if the node has no children or psuedo-children
    {
        let node = &doc.nodes[container_node_id];
        if node.children.is_empty() && node.before().is_none() && node.after().is_none() {
            return;
        }
    }

    let container_display = doc.nodes[container_node_id].display_style().unwrap_or(
        match doc.nodes[container_node_id].data.kind() {
            NodeKind::AnonymousBlock => Display::Block,
            _ => Display::Inline,
        },
    );

    match container_display.inside() {
        DisplayInside::None => {}
        DisplayInside::Contents => {
            doc.nodes[container_node_id]
                .remove_damage(CONSTRUCT_BOX | CONSTRUCT_DESCENDENT | CONSTRUCT_FC);
            // display:contents is transparent for box generation: hoist the
            // children THEMSELVES (not their layout children) into the
            // parent, recursing only through nested contents nodes.
            push_hoisted_children_and_pseudos(doc, container_node_id, out, wrap);
        }
        DisplayInside::Flex | DisplayInside::Grid => {
            // ::before/::after pseudos must be checked too: a pseudo with
            // display:contents hoists its text content into the container.
            let container = &doc.nodes[container_node_id];
            let has_text_node_or_contents = container
                .children
                .iter()
                .copied()
                .chain(container.before())
                .chain(container.after())
                .map(|child_id| &doc.nodes[child_id])
                .any(|child| {
                    let display = child.display_style().unwrap_or(Display::inline());
                    let node_kind = child.data.kind();
                    display.inside() == DisplayInside::Contents || node_kind == NodeKind::Text
                });

            if !has_text_node_or_contents {
                push_non_whitespace_children_and_pseudos(
                    &mut out.children,
                    &doc.nodes[container_node_id],
                );
            } else {
                collect_complex_layout_children(
                    doc,
                    container_node_id,
                    out,
                    true,
                    text_item_needs_wrap,
                );
            }

            // Flex/grid items are laid out in order-modified document order.
            sort_layout_children_by_order(&doc.nodes, &mut out.children);
        }

        DisplayInside::Table => {
            let (table_context, tlayout_children) = build_table_context(doc, container_node_id);
            #[allow(clippy::arc_with_non_send_sync)]
            let data = SpecialElementData::TableRoot(Arc::new(table_context));
            doc.nodes[container_node_id]
                .flags
                .insert(NodeFlags::IS_TABLE_ROOT);
            doc.nodes[container_node_id]
                .data
                .downcast_element_mut()
                .unwrap()
                .special_data = data;
            if let Some(before) = doc.nodes[container_node_id].before() {
                out.push(before, doc);
            }
            out.extend(&tlayout_children, doc);
            if let Some(after) = doc.nodes[container_node_id].after() {
                out.push(after, doc);
            }
        }

        // Flow, FlowRoot and TableCell, plus internal table displays (row,
        // row group, column, ...) occurring outside of a table. Blitz does
        // not yet generate anonymous table wrapper boxes for the latter, so
        // they are laid out as flow containers, which crucially ensures
        // their text children get wrapped rather than being pushed as bare
        // layout children (text nodes carry no style and cannot be laid out
        // as block/flex/grid items).
        _ => {
            let mut classification = FlowClassification::default();
            classify_flow_children(doc, container_node_id, &mut classification);

            if classification.all_out_of_flow {
                // Contents-transparent: a display:contents child may be
                // holding the out-of-flow elements (otherwise the contents
                // node itself would be pushed as a layout box).
                let wrap = Some(WrapContext {
                    container_node_id,
                    needs_wrap: text_item_needs_wrap,
                });
                return push_hoisted_children_and_pseudos(doc, container_node_id, out, wrap);
            }

            // TODO: fix display:contents
            if classification.all_inline {
                let existing_layout = doc.nodes[container_node_id]
                    .element_data_mut()
                    .and_then(|el| el.inline_layout_data.take());
                let layout = existing_layout.unwrap_or_else(|| Box::new(TextLayout::new()));

                // Queue node for inline layout construction. Deferring construction of inline layouts to a
                // dedicated phase allows us to multithread the expensive text shaping step.
                doc.deferred_construction_nodes.push(ConstructionTask {
                    node_id: container_node_id,
                    data: ConstructionTaskData::InlineLayout(layout),
                });
                doc.nodes[container_node_id]
                    .flags
                    .insert(NodeFlags::IS_INLINE_ROOT);

                find_inline_layout_embedded_boxes(doc, container_node_id, &mut out.children);
                return;
            }

            // If the children are either all inline or all block then simply return the regular children
            // as the layout children
            if classification.all_block & !classification.has_contents {
                return push_non_whitespace_children_and_pseudos(
                    &mut out.children,
                    &doc.nodes[container_node_id],
                );
            } else if classification.all_inline & !classification.has_contents {
                return push_children_and_pseudos(&mut out.children, &doc.nodes[container_node_id]);
            }

            collect_complex_layout_children(
                doc,
                container_node_id,
                out,
                false,
                block_item_needs_wrap,
            );
        }
    }
}

/// Extract the text generated by a pseudo-element's `content` property
/// (only string content items are currently supported; other item types
/// are skipped).
fn pe_content_text(style: &style::properties::ComputedValues) -> Option<String> {
    match &style.get_counters().content {
        Content::Items(item_data) => {
            let items = &item_data.items[0..item_data.alt_start];
            let mut text = String::new();
            let mut has_string = false;
            for item in items {
                // TODO: other types of content
                if let ContentItem::String(owned_str) = item {
                    text.push_str(owned_str);
                    has_string = true;
                }
            }
            has_string.then_some(text)
        }
        _ => None,
    }
}

fn flush_pseudo_elements(doc: &mut BaseDocument, node_id: NodeId) {
    let (before_style, after_style, before_node_id, after_node_id) = {
        let node = &doc.nodes[node_id];

        let before_node_id = node.before();
        let after_node_id = node.after();

        // Note: yes these are kinda backwards
        let style_data = node.try_stylo_element_data().and_then(|s| s.get());
        let before_style = style_data
            .as_ref()
            .and_then(|d| d.styles.pseudos.as_array()[1].clone());
        let after_style = style_data
            .as_ref()
            .and_then(|d| d.styles.pseudos.as_array()[0].clone());

        (before_style, after_style, before_node_id, after_node_id)
    };

    // Sync pseudo element
    // TODO: Make incremental
    for (idx, pe_style, pe_node_id) in [
        (1, before_style, before_node_id),
        (0, after_style, after_node_id),
    ] {
        // Delete psuedo element if it exists but shouldn't
        if let (Some(pe_node_id), None) = (pe_node_id, &pe_style) {
            doc.remove_and_drop_pe(pe_node_id);
            let node = &mut doc.nodes[node_id];
            node.set_pe_by_index(idx, None);
            node.insert_damage(ALL_DAMAGE);
        }

        // Create pseudo element if it should exist but doesn't
        if let (None, Some(pe_style)) = (pe_node_id, &pe_style) {
            let new_node_id = doc.create_node(NodeData::AnonymousBlock(Box::new(
                ElementData::new(DUMMY_NAME, Vec::new()),
            )));
            doc.nodes[new_node_id].parent = Some(node_id);
            doc.nodes[new_node_id].layout_parent.set(Some(node_id));
            if doc.nodes[node_id].flags.contains(NodeFlags::IS_IN_DOCUMENT) {
                doc.nodes[new_node_id]
                    .flags
                    .insert(NodeFlags::IS_IN_DOCUMENT);
            }

            if let Some(text) = pe_content_text(pe_style) {
                let text_node_id = doc.create_text_node(&text);
                doc.nodes[text_node_id].parent = Some(new_node_id);
                doc.nodes[new_node_id].children.push(text_node_id);
            }

            let mut element_data = StyloElementData::default();
            element_data.styles.primary = Some(pe_style.clone());
            element_data.set_restyled();
            element_data.damage = ALL_DAMAGE;
            *doc.nodes[new_node_id]
                .stylo_element_data_mut()
                .ensure_init_mut() = element_data;

            let node = &mut doc.nodes[node_id];
            node.set_pe_by_index(idx, Some(new_node_id));
            node.insert_damage(ALL_DAMAGE);

            doc.pending_style_image_nodes.push(new_node_id);
        }

        // Else: Update psuedo element
        if let (Some(pe_node_id), Some(pe_style)) = (pe_node_id, pe_style) {
            // Sync the pseudo-element's text node with its `content` style, which
            // may have changed (e.g. `details[open] summary::after { content: ... }`).
            //
            // Note: this deliberately compares the text itself rather than relying on
            // the style-pointer comparison below, as the pseudo-element's style may
            // already have been updated by `sync_pseudo_element_styles` during the
            // style traversal without the text having been updated.
            let new_text = pe_content_text(&pe_style);
            let existing_text_node_id = doc.nodes[pe_node_id]
                .children
                .first()
                .copied()
                .filter(|&child_id| doc.nodes[child_id].is_text_node());
            match (existing_text_node_id, new_text) {
                (Some(text_node_id), Some(new_text)) => {
                    let text_data = doc.nodes[text_node_id].text_data_mut().unwrap();
                    if text_data.content != new_text {
                        text_data.content = new_text;
                        doc.nodes[node_id].insert_damage(ALL_DAMAGE);
                    }
                }
                (None, Some(new_text)) => {
                    let text_node_id = doc.create_text_node(&new_text);
                    doc.nodes[text_node_id].parent = Some(pe_node_id);
                    doc.nodes[pe_node_id].children.push(text_node_id);
                    doc.nodes[node_id].insert_damage(ALL_DAMAGE);
                }
                (Some(text_node_id), None) => {
                    doc.nodes[pe_node_id]
                        .children
                        .retain(|&child_id| child_id != text_node_id);
                    doc.remove_node_from_tree(text_node_id);
                    doc.nodes[node_id].insert_damage(ALL_DAMAGE);
                }
                (None, None) => {}
            }

            let mut node_styles = doc.nodes[pe_node_id]
                .try_stylo_element_data_mut()
                .and_then(|s| s.get_mut());
            let node_styles = &mut node_styles.as_mut().unwrap();
            node_styles.damage.insert(ALL_DAMAGE);
            let primary_styles = &mut node_styles.styles.primary;

            if !std::ptr::eq(&**primary_styles.as_ref().unwrap(), &*pe_style) {
                *primary_styles = Some(pe_style);
                node_styles.set_restyled();
                doc.pending_style_image_nodes.push(pe_node_id);
            }
        }
    }
}

/// Handles the cases where there are text nodes or inline nodes that need to be wrapped in an anonymous block node
fn collect_complex_layout_children(
    doc: &mut BaseDocument,
    container_node_id: NodeId,
    out: &mut LayoutChildren,
    hide_whitespace: bool,
    needs_wrap: fn(NodeKind, DisplayOutside) -> bool,
) {
    doc.iter_children_and_pseudos_mut(container_node_id, |child_id, doc| {
        // Get node kind (text, element, comment, etc)
        let child_node_kind = doc.nodes[child_id].data.kind();

        // Get Display style. Default to inline because nodes without styles are probably text nodes
        let contains_block = doc.nodes[child_id].is_or_contains_block();
        let child_display = &doc.nodes[child_id]
            .display_style()
            .unwrap_or(Display::inline());
        let display_inside = child_display.inside();
        let display_outside = if contains_block {
            DisplayOutside::Block
        } else {
            child_display.outside()
        };

        let is_whitespace_node = doc.nodes[child_id].is_whitespace_node();

        // Skip comment nodes. Note that we do *not* skip `Display::None` nodes as they may need to be hidden.
        // Taffy knows how to deal with `Display::None` children.
        //
        // Also hide all-whitespace flexbox children as these should be ignored
        if child_node_kind == NodeKind::Comment || (hide_whitespace && is_whitespace_node) {
            // return;
        }
        // Recurse into `Display::Contents` nodes, wrapping hoisted text and
        // inline children as if they were direct children of this container
        else if display_inside == DisplayInside::Contents {
            let wrap = Some(WrapContext {
                container_node_id,
                needs_wrap,
            });
            collect_layout_children_with_wrap(doc, child_id, out, wrap)
        }
        // Push nodes that need wrapping into the current "anonymous block container".
        // If there is not an open one then we create one.
        else if needs_wrap(child_node_kind, display_outside) {
            out.push_wrapped(container_node_id, child_id, doc);
        }
        // Else push the child directly (and close any open "anonymous block container")
        else {
            out.push(child_id, doc);
        }
    });

    // If anonymous block node only contains whitespace then delete it, else push it
    out.maybe_push_anon_block(doc);
}

fn create_text_editor(doc: &mut BaseDocument, input_element_id: NodeId, is_multiline: bool) {
    let node = &mut doc.nodes[input_element_id];
    let parley_style = node
        .primary_styles()
        .as_ref()
        .map(|s| stylo_to_parley::style(node.id, s, false))
        .unwrap_or_default();
    let alignment = node
        .primary_styles()
        .map(|s| stylo_to_parley::text_align(s.clone_text_align()))
        .unwrap_or(parley::layout::Alignment::Start);
    let base_direction = node
        .primary_styles()
        .map(|s| stylo_to_parley::base_direction(s.clone_direction(), s.clone_unicode_bidi()))
        .unwrap_or(parley::BaseDirection::Auto);

    let initial_text = if is_multiline {
        node.text_content()
    } else {
        node.attr(local_name!("value")).unwrap_or("").to_string()
    };
    let element = &mut node.data.downcast_element_mut().unwrap();
    if !matches!(element.special_data, SpecialElementData::TextInput(_)) {
        let mut text_input_data = TextInputData::new(is_multiline);
        let editor = &mut text_input_data.editor;
        editor.set_text(&initial_text);
        element.special_data = SpecialElementData::TextInput(text_input_data);
    }

    let SpecialElementData::TextInput(text_input_data) = &mut element.special_data else {
        unreachable!();
    };

    let editor = &mut text_input_data.editor;
    editor.set_scale(doc.viewport.scale_f64() as f32);
    editor.set_width(None);

    let styles = editor.edit_styles();
    styles.retain(|_| false);
    styles.insert(StyleProperty::FontFamily(parley_style.font_family));
    styles.insert(StyleProperty::FontSize(parley_style.font_size));
    styles.insert(StyleProperty::FontWidth(parley_style.font_width));
    styles.insert(StyleProperty::FontStyle(parley_style.font_style));
    styles.insert(StyleProperty::FontWeight(parley_style.font_weight));
    styles.insert(StyleProperty::FontVariations(parley_style.font_variations));
    styles.insert(StyleProperty::FontFeatures(parley_style.font_features));
    styles.insert(StyleProperty::LineHeight(parley_style.line_height));
    styles.insert(StyleProperty::WordSpacing(parley_style.word_spacing));
    styles.insert(StyleProperty::LetterSpacing(parley_style.letter_spacing));
    styles.insert(StyleProperty::WordBreak(parley_style.word_break));
    styles.insert(StyleProperty::OverflowWrap(parley_style.overflow_wrap));
    styles.insert(StyleProperty::TextWrapMode(parley_style.text_wrap_mode));
    styles.insert(StyleProperty::WhiteSpaceCollapse(
        parley_style.white_space_collapse,
    ));
    styles.insert(StyleProperty::Brush(parley_style.brush));
    editor.set_alignment(alignment);
    editor.set_base_direction(base_direction);

    editor.refresh_layout(&mut doc.font_ctx.lock().unwrap(), &mut doc.layout_ctx);
}

fn create_checkbox_input(doc: &mut BaseDocument, input_element_id: NodeId) {
    let node = &mut doc.nodes[input_element_id];

    let element = &mut node.data.downcast_element_mut().unwrap();
    if !matches!(element.special_data, SpecialElementData::CheckboxInput(_)) {
        let checked = element.has_attr(local_name!("checked"));
        element.special_data = SpecialElementData::CheckboxInput(checked);
        element.set_checkbox_input_checked(checked);
    }
}

/// Find and return the "layout_children" (inline boxes) for an inline layout
/// without actually constructing the layout. This allows us to defer the expensive
/// construction of the Parley layout (which invokes text shaping) to a paralell phase.
pub(crate) fn find_inline_layout_embedded_boxes(
    doc: &mut BaseDocument,
    inline_context_root_node_id: NodeId,
    layout_children: &mut ThinVec<NodeId>,
) {
    flush_inline_pseudos_recursive(doc, inline_context_root_node_id);

    iter_children_and_pseudos!(doc.nodes[inline_context_root_node_id], |child_id| {
        find_inline_layout_embedded_boxes_recursive(
            &mut doc.nodes,
            inline_context_root_node_id,
            child_id,
            layout_children,
        );
    });

    fn flush_inline_pseudos_recursive(doc: &mut BaseDocument, node_id: NodeId) {
        doc.iter_children_mut(node_id, |child_id, doc| {
            flush_pseudo_elements(doc, child_id);
            let display = doc.nodes[node_id]
                .display_style()
                .unwrap_or(Display::inline());
            let do_recurse = match (display.outside(), display.inside()) {
                (DisplayOutside::None, DisplayInside::Contents) => true,
                (DisplayOutside::Inline, DisplayInside::Flow) => true,
                (_, _) => false,
            };
            if do_recurse {
                flush_inline_pseudos_recursive(doc, child_id);
            }
        });
    }

    fn find_inline_layout_embedded_boxes_recursive(
        nodes: &mut crate::NodeTree,
        parent_id: NodeId,
        node_id: NodeId,
        layout_children: &mut ThinVec<NodeId>,
    ) {
        let node = &mut nodes[node_id];

        // Set layout_parent for node.
        node.layout_parent.set(Some(parent_id));

        match &node.data {
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                // if the input type is hidden, hide it
                if *element_data.name.local == *"input" {
                    if let Some("hidden") = element_data.attr(local_name!("type")) {
                        return;
                    }
                }

                let display = node.display_style().unwrap_or(Display::inline());

                match (display.outside(), display.inside()) {
                    (DisplayOutside::None, DisplayInside::None) => {
                        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                        iter_children!(nodes[node_id], |child_id| {
                            find_inline_layout_embedded_boxes_recursive(
                                nodes,
                                parent_id,
                                child_id,
                                layout_children,
                            );
                        });
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow) => {
                        let tag_name = &element_data.name.local;

                        if is_inline_box_element(tag_name) {
                            layout_children.push(node_id);
                        } else if *tag_name == local_name!("br") {
                            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                        } else {
                            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            iter_children_and_pseudos!(nodes[node_id], |child_id| {
                                find_inline_layout_embedded_boxes_recursive(
                                    nodes,
                                    node_id,
                                    child_id,
                                    layout_children,
                                );
                            });
                        }
                    }
                    // Inline box
                    (_, _) => {
                        layout_children.push(node_id);
                    }
                };
            }
            NodeData::Comment { .. } | NodeData::Text(_) => {
                node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            }
            NodeData::Document(_) => unreachable!(),
        }
    }
}

/// Queue an anonymous inline root for text shaping and give it the embedded
/// boxes its inline formatting context needs. Anonymous table cells are made
/// while the table context is built, after the ordinary layout-children walk
/// has passed their parent, so they have to join the deferred pass here.
pub(crate) fn queue_anonymous_inline_root(doc: &mut BaseDocument, node_id: NodeId) {
    let existing = doc.nodes[node_id]
        .element_data_mut()
        .and_then(|element| element.inline_layout_data.take());
    doc.deferred_construction_nodes.push(ConstructionTask {
        node_id,
        data: ConstructionTaskData::InlineLayout(
            existing.unwrap_or_else(|| Box::new(TextLayout::new())),
        ),
    });
    doc.nodes[node_id].flags.insert(NodeFlags::IS_INLINE_ROOT);

    let mut layout_children = ThinVec::new();
    find_inline_layout_embedded_boxes(doc, node_id, &mut layout_children);
    doc.nodes[node_id]
        .layout_children
        .replace(Some(layout_children));
}

/// Ruby structure recorded while an inline formatting context is flattened into Parley text.
#[derive(Default)]
struct RubyBuild {
    text_len: usize,
    ranges: Vec<std::ops::Range<usize>>,
    pairs: Vec<RubyPair>,
    emphasis: Vec<(std::ops::Range<usize>, crate::util::Color)>,
    containers: Vec<RubyBuildContainer>,
    annotation_depth: usize,
}

struct RubyBuildContainer {
    position: RubyPosition,
    pending_base: Vec<std::ops::Range<usize>>,
    last_base: Vec<std::ops::Range<usize>>,
    next_annotation_level: usize,
    implicit_annotation_level: Option<usize>,
}

impl RubyBuild {
    fn record_base_range(&mut self, range: std::ops::Range<usize>) {
        if self.annotation_depth == 0
            && let Some(container) = self.containers.last_mut()
            && !range.is_empty()
        {
            container.pending_base.push(range);
        }
    }

    fn record_annotation(
        &mut self,
        range: std::ops::Range<usize>,
        level: usize,
        position: RubyPosition,
    ) {
        let Some(container) = self.containers.last_mut() else {
            return;
        };
        if container.pending_base.is_empty() {
            container.pending_base.clone_from(&container.last_base);
        } else {
            container.last_base.clone_from(&container.pending_base);
        }
        if container.pending_base.is_empty() || range.is_empty() {
            return;
        }

        let side = match position {
            RubyPosition::Over => RubySide::Over,
            RubyPosition::Under => RubySide::Under,
            RubyPosition::AlternateOver if level % 2 == 0 => RubySide::Over,
            RubyPosition::AlternateOver => RubySide::Under,
            RubyPosition::AlternateUnder if level % 2 == 0 => RubySide::Under,
            RubyPosition::AlternateUnder => RubySide::Over,
        };
        if let Some(previous) = self.pairs.last_mut()
            && previous.base_ranges == container.pending_base
            && previous.side == side
            && previous.annotation_range.end == range.start
        {
            previous.annotation_range.end = range.end;
            container.pending_base.clear();
            return;
        }
        self.pairs.push(RubyPair {
            base_ranges: container.pending_base.clone(),
            annotation_range: range,
            side,
        });
        container.pending_base.clear();
    }
}

/// The character an element's `text-emphasis-style` asks for, if any.
///
/// The shapes are the ones CSS Text Decoration 3 5.5 names, so the mark is a glyph like any
/// other and is shaped with the page's own font fallback.
fn emphasis_char(styles: &style::properties::ComputedValues) -> Option<char> {
    use style::values::computed::TextEmphasisStyle;
    use style::values::specified::text::{TextEmphasisFillMode, TextEmphasisShapeKeyword};

    match &styles.get_inherited_text().text_emphasis_style {
        TextEmphasisStyle::None => None,
        TextEmphasisStyle::String(string) => string.chars().next(),
        TextEmphasisStyle::Keyword { fill, shape } => Some(match (fill, shape) {
            (TextEmphasisFillMode::Filled, TextEmphasisShapeKeyword::Dot) => '\u{2022}',
            (TextEmphasisFillMode::Open, TextEmphasisShapeKeyword::Dot) => '\u{25E6}',
            (TextEmphasisFillMode::Filled, TextEmphasisShapeKeyword::Circle) => '\u{25CF}',
            (TextEmphasisFillMode::Open, TextEmphasisShapeKeyword::Circle) => '\u{25CB}',
            (TextEmphasisFillMode::Filled, TextEmphasisShapeKeyword::DoubleCircle) => '\u{25C9}',
            (TextEmphasisFillMode::Open, TextEmphasisShapeKeyword::DoubleCircle) => '\u{25CE}',
            (TextEmphasisFillMode::Filled, TextEmphasisShapeKeyword::Triangle) => '\u{25B2}',
            (TextEmphasisFillMode::Open, TextEmphasisShapeKeyword::Triangle) => '\u{25B3}',
            (TextEmphasisFillMode::Filled, TextEmphasisShapeKeyword::Sesame) => '\u{FE45}',
            (TextEmphasisFillMode::Open, TextEmphasisShapeKeyword::Sesame) => '\u{FE46}',
        }),
    }
}

fn collect_inline_note_nodes(nodes: &crate::NodeTree, root: NodeId) -> Vec<NodeId> {
    fn walk(nodes: &crate::NodeTree, node_id: NodeId, inside_ruby: bool, notes: &mut Vec<NodeId>) {
        let node = &nodes[node_id];
        let Some(element) = node.element_data() else {
            return;
        };
        if let Some(display) = node.display_style()
            && matches!(display.outside(), DisplayOutside::None)
            && matches!(display.inside(), DisplayInside::None)
        {
            return;
        }

        let is_ruby_text = matches!(&*element.name.local, "rt" | "rtc");
        let in_ruby = inside_ruby || is_ruby_text;
        if !in_ruby
            && node.primary_styles().is_some_and(|style| {
                matches!(
                    style.clone__hutu_note_placement(),
                    stylo_to_parley::stylo::HutuNotePlacement::Margin
                        | stylo_to_parley::stylo::HutuNotePlacement::Interline
                )
            })
        {
            return;
        }
        let is_inline_note = !in_ruby
            && node.primary_styles().is_some_and(|style| {
                style.clone__hutu_note_placement()
                    == stylo_to_parley::stylo::HutuNotePlacement::Inline
            });
        if is_inline_note {
            notes.push(node_id);
            return;
        }

        if let Some(before) = node.before() {
            walk(nodes, before, in_ruby, notes);
        }
        for child in node.children.iter().copied() {
            walk(nodes, child, in_ruby, notes);
        }
        if let Some(after) = node.after() {
            walk(nodes, after, in_ruby, notes);
        }
    }

    let mut notes = Vec::new();
    let node = &nodes[root];
    if let Some(before) = node.before() {
        walk(nodes, before, false, &mut notes);
    }
    for child in node.children.iter().copied() {
        walk(nodes, child, false, &mut notes);
    }
    if let Some(after) = node.after() {
        walk(nodes, after, false, &mut notes);
    }
    notes
}

fn is_inside_ruby(nodes: &crate::NodeTree, node_id: NodeId) -> bool {
    let mut current = Some(node_id);
    while let Some(id) = current {
        let node = &nodes[id];
        if node
            .element_data()
            .is_some_and(|element| matches!(&*element.name.local, "rt" | "rtc"))
        {
            return true;
        }
        current = node.parent;
    }
    false
}

fn collect_interline_note_nodes(nodes: &crate::NodeTree, root: NodeId) -> Vec<NodeId> {
    fn walk(
        nodes: &crate::NodeTree,
        node_id: NodeId,
        inside_ruby: bool,
        inside_inline_note: bool,
        notes: &mut Vec<NodeId>,
    ) {
        let node = &nodes[node_id];
        let Some(element) = node.element_data() else {
            return;
        };
        if let Some(display) = node.display_style()
            && matches!(display.outside(), DisplayOutside::None)
            && matches!(display.inside(), DisplayInside::None)
        {
            return;
        }
        if let Some(display) = node.display_style()
            && !matches!(display.outside(), DisplayOutside::Inline)
        {
            return;
        }
        if node
            .element_data()
            .is_some_and(|element| is_inline_box_element(&element.name.local))
        {
            return;
        }

        let is_ruby_text = matches!(&*element.name.local, "rt" | "rtc");
        let in_ruby = inside_ruby || is_ruby_text;
        let placement = node
            .primary_styles()
            .map(|style| style.clone__hutu_note_placement());
        if !in_ruby && placement == Some(stylo_to_parley::stylo::HutuNotePlacement::Margin) {
            return;
        }
        if !in_ruby && placement == Some(stylo_to_parley::stylo::HutuNotePlacement::Interline) {
            notes.push(node_id);
            return;
        }
        if inside_inline_note
            && !in_ruby
            && placement == Some(stylo_to_parley::stylo::HutuNotePlacement::Inline)
        {
            return;
        }
        let in_inline_note = inside_inline_note
            || (!in_ruby && placement == Some(stylo_to_parley::stylo::HutuNotePlacement::Inline));

        if let Some(before) = node.before() {
            walk(nodes, before, in_ruby, in_inline_note, notes);
        }
        for child in node.children.iter().copied() {
            walk(nodes, child, in_ruby, in_inline_note, notes);
        }
        if let Some(after) = node.after() {
            walk(nodes, after, in_ruby, in_inline_note, notes);
        }
    }

    let mut notes = Vec::new();
    let node = &nodes[root];
    if let Some(before) = node.before() {
        walk(nodes, before, false, false, &mut notes);
    }
    for child in node.children.iter().copied() {
        walk(nodes, child, false, false, &mut notes);
    }
    if let Some(after) = node.after() {
        walk(nodes, after, false, false, &mut notes);
    }
    notes
}

fn interline_marker_id(index: usize) -> u64 {
    u64::MAX - index as u64
}

fn interline_marker_index(id: u64, count: usize) -> Option<usize> {
    let index = u64::MAX.checked_sub(id)? as usize;
    (index <= count).then_some(index)
}

fn force_writing_mode_features(style: &mut parley::TextStyle<TextBrush>, vertical: bool) {
    let parley::FontFeatures::List(list) = &mut style.font_features else {
        return;
    };
    let mut features = list.to_vec();
    features.retain(|feature| feature.tag.to_bytes() != *b"vert");
    if vertical {
        features.push(
            parley::FontFeature::parse_css_list("'vert' 1")
                .next()
                .transpose()
                .ok()
                .flatten()
                .expect("valid vert feature"),
        );
    }
    features.sort_by_key(|feature| feature.tag);
    *list = std::borrow::Cow::Owned(features);
}

pub(crate) fn inline_note_segments(
    layout: &parley::layout::Layout<TextBrush>,
    text: &str,
    annotations: &[std::ops::Range<usize>],
) -> Vec<crate::node::InlineNoteSegment> {
    let mut segments = Vec::with_capacity(layout.len());
    let inline_boxes: Vec<_> = layout.inline_boxes().collect();
    let mut annotation_ranges = annotations.to_vec();
    annotation_ranges.sort_by_key(|range| range.start);
    let mut merged_annotations =
        Vec::<std::ops::Range<usize>>::with_capacity(annotation_ranges.len());
    for range in annotation_ranges {
        match merged_annotations.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged_annotations.push(range),
        }
    }
    let is_annotation = |text_range: std::ops::Range<usize>| {
        let index = merged_annotations.partition_point(|range| range.end <= text_range.start);
        merged_annotations
            .get(index)
            .is_some_and(|range| range.start <= text_range.start && text_range.end <= range.end)
    };
    let categories =
        icu_properties::CodePointMapData::<icu_properties::props::GeneralCategory>::new();
    let break_sensitive = |character: char| {
        use icu_properties::props::GeneralCategory as Category;
        character.is_whitespace()
            || matches!(
                categories.get(character),
                Category::SpaceSeparator
                    | Category::LineSeparator
                    | Category::ParagraphSeparator
                    | Category::ConnectorPunctuation
                    | Category::DashPunctuation
                    | Category::OpenPunctuation
                    | Category::ClosePunctuation
                    | Category::InitialPunctuation
                    | Category::FinalPunctuation
                    | Category::OtherPunctuation
            )
    };

    for (line_index, line) in layout.lines().enumerate() {
        let mut run_spans: Vec<_> = line
            .runs()
            .map(|run| crate::node::InlineNoteRunSpan {
                text_range: run.text_range(),
                item_index: run.index(),
            })
            .collect();
        run_spans.sort_by_key(|span| span.text_range.start);
        let mut clusters: Vec<_> = line.runs().flat_map(|run| run.clusters()).collect();
        clusters.sort_by_key(|cluster| cluster.text_range().start);
        let mut units = Vec::with_capacity(clusters.len());
        let mut at = 0;

        while at < clusters.len() {
            let start = at;
            let mut end = at + 1;
            while end < clusters.len()
                && (clusters[end].is_ligature_continuation()
                    || is_annotation(clusters[end].text_range()))
            {
                end += 1;
            }

            let start_byte = clusters[start].text_range().start;
            let end_byte = clusters[end - 1].text_range().end;
            let shaped_clusters = clusters[start].shaped_clusters_range().start
                ..clusters[end - 1].shaped_clusters_range().end;
            let measure = |first_line,
                           line_start,
                           line_end,
                           hanging_start,
                           force_hanging,
                           allow_hanging,
                           last_hanging| {
                clusters[start..end]
                    .iter()
                    .map(|cluster| {
                        cluster.advance_with_note_line_range_and_hanging(
                            shaped_clusters.start,
                            shaped_clusters.end,
                            first_line,
                            line_start,
                            line_end,
                            hanging_start && cluster.first_hanging_at_line_start(),
                            force_hanging && cluster.force_hanging_at_line_end()
                                || allow_hanging && cluster.allow_hanging_at_line_end()
                                || last_hanging && cluster.last_hanging_at_line_end(),
                            false,
                        )
                    })
                    .sum::<f32>()
            };
            let advance = measure(false, false, false, false, false, false, false);
            let line_start_advance = measure(false, true, false, false, false, false, false);
            let line_start_hanging_advance = measure(false, true, false, true, false, false, false);
            let line_end_advance = measure(false, false, true, false, false, false, false);
            let line_end_hanging_advance = measure(false, false, true, false, true, false, false);
            let line_end_allow_hanging_advance =
                measure(false, false, true, false, false, true, false);
            let line_end_last_hanging_advance =
                measure(false, false, true, false, false, false, true);
            let first_line_start_advance = measure(true, true, false, false, false, false, false);
            let first_line_start_hanging_advance =
                measure(true, true, false, true, false, false, false);
            let line_edges_advance = measure(false, true, true, false, false, false, false);
            let line_edges_hanging_advance = measure(false, true, true, false, true, false, false);
            let line_edges_allow_hanging_advance =
                measure(false, true, true, false, false, true, false);
            let line_edges_last_hanging_advance =
                measure(false, true, true, false, false, false, true);
            let line_edges_start_hanging_advance =
                measure(false, true, true, true, false, false, false);
            let first_line_edges_advance = measure(true, true, true, false, false, false, false);
            let first_line_edges_hanging_advance =
                measure(true, true, true, false, true, false, false);
            let first_line_edges_allow_hanging_advance =
                measure(true, true, true, false, false, true, false);
            let first_line_edges_last_hanging_advance =
                measure(true, true, true, false, false, false, true);
            let first_line_edges_start_hanging_advance =
                measure(true, true, true, true, false, false, false);
            let (line_over, line_under) = clusters[start..end]
                .iter()
                .map(|cluster| cluster.line_box_over_under())
                .fold(
                    (0.0_f32, 0.0_f32),
                    |(over, under), (next_over, next_under)| {
                        (over.max(next_over), under.max(next_under))
                    },
                );
            let can_split_after = if end == clusters.len() {
                true
            } else {
                let before = text
                    .get(..end_byte)
                    .and_then(|slice| slice.chars().next_back());
                let after_range = clusters[end].text_range();
                let after = text.get(after_range).and_then(|slice| slice.chars().next());
                clusters[end].is_soft_wrap_opportunity_before()
                    || !(before.is_some_and(break_sensitive) || after.is_some_and(break_sensitive))
            };

            units.push(crate::node::InlineNoteUnit {
                text_range: start_byte..end_byte,
                shaped_clusters,
                inline_box_index: None,
                atomic_node_id: None,
                line_item_index: clusters[start].run().index(),
                visual_order_index: 0,
                inline_box_block_offset: 0.0,
                line_height: clusters[start].line_height(),
                line_over,
                line_under,
                advance,
                line_start_advance,
                line_start_hanging_advance,
                line_end_advance,
                line_end_hanging_advance,
                line_end_allow_hanging_advance,
                line_end_last_hanging_advance,
                first_line_start_advance,
                first_line_start_hanging_advance,
                starts_with_hanging_opening: clusters[start].first_hanging_at_line_start(),
                line_edges_advance,
                line_edges_hanging_advance,
                line_edges_start_hanging_advance,
                line_edges_allow_hanging_advance,
                line_edges_last_hanging_advance,
                first_line_edges_advance,
                first_line_edges_hanging_advance,
                first_line_edges_allow_hanging_advance,
                first_line_edges_last_hanging_advance,
                first_line_edges_start_hanging_advance,
                force_hanging_at_end: clusters[start..end]
                    .iter()
                    .any(|cluster| cluster.force_hanging_at_line_end()),
                allow_hanging_at_end: clusters[start..end]
                    .iter()
                    .any(|cluster| cluster.allow_hanging_at_line_end()),
                last_hanging_at_end: clusters[start..end]
                    .iter()
                    .any(|cluster| cluster.last_hanging_at_line_end()),
                is_justification_opportunity: clusters[start].is_justification_opportunity(),
                is_word_separator: clusters[start].is_word_separator(),
                can_split_after,
            });
            at = end;
        }

        for item in line.items() {
            let parley::layout::PositionedLayoutItem::InlineBox(inline_box) = item else {
                continue;
            };
            if !matches!(
                inline_box.kind,
                InlineBoxKind::InFlow | InlineBoxKind::InlineEdge | InlineBoxKind::HangBoundary
            ) {
                continue;
            }
            let Some(layout_box) = inline_boxes.get(inline_box.index) else {
                continue;
            };
            let baseline = inline_box.baseline.unwrap_or(inline_box.height);
            let (line_over, line_under) = if inline_box.kind == InlineBoxKind::InFlow {
                (baseline, inline_box.height - baseline)
            } else {
                (0.0, 0.0)
            };
            units.push(crate::node::InlineNoteUnit {
                text_range: layout_box.index..layout_box.index,
                shaped_clusters: 0..0,
                inline_box_index: Some(inline_box.index),
                atomic_node_id: (inline_box.kind == InlineBoxKind::InFlow).then_some(layout_box.id),
                line_item_index: inline_box.item_index,
                visual_order_index: 0,
                inline_box_block_offset: inline_box.y - line.metrics().block_min_coord,
                line_height: inline_box.height,
                line_over,
                line_under,
                advance: inline_box.width,
                line_start_advance: inline_box.width,
                line_start_hanging_advance: inline_box.width,
                line_end_advance: inline_box.width,
                line_end_hanging_advance: inline_box.width,
                line_end_allow_hanging_advance: inline_box.width,
                line_end_last_hanging_advance: inline_box.width,
                first_line_start_advance: inline_box.width,
                first_line_start_hanging_advance: inline_box.width,
                starts_with_hanging_opening: false,
                line_edges_advance: inline_box.width,
                line_edges_hanging_advance: inline_box.width,
                line_edges_start_hanging_advance: inline_box.width,
                line_edges_allow_hanging_advance: inline_box.width,
                line_edges_last_hanging_advance: inline_box.width,
                first_line_edges_advance: inline_box.width,
                first_line_edges_hanging_advance: inline_box.width,
                first_line_edges_allow_hanging_advance: inline_box.width,
                first_line_edges_last_hanging_advance: inline_box.width,
                first_line_edges_start_hanging_advance: inline_box.width,
                force_hanging_at_end: false,
                allow_hanging_at_end: false,
                last_hanging_at_end: false,
                is_justification_opportunity: false,
                is_word_separator: false,
                can_split_after: true,
            });
        }
        units.sort_by_key(|unit| {
            (
                unit.text_range.start,
                u8::from(unit.inline_box_index.is_none()),
                unit.line_item_index,
            )
        });
        let item_directions = line
            .runs()
            .map(|run| (run.index() as usize, run.is_rtl()))
            .collect::<std::collections::HashMap<_, _>>();
        let mut visual_order = (0..units.len()).collect::<Vec<_>>();
        visual_order.sort_unstable_by(|left, right| {
            let left_unit = &units[*left];
            let right_unit = &units[*right];
            left_unit
                .line_item_index
                .cmp(&right_unit.line_item_index)
                .then_with(|| {
                    let is_rtl = item_directions
                        .get(&left_unit.line_item_index)
                        .copied()
                        .unwrap_or_else(|| layout.is_rtl());
                    match (left_unit.inline_box_index, right_unit.inline_box_index) {
                        (None, None) if is_rtl => {
                            right_unit.text_range.start.cmp(&left_unit.text_range.start)
                        }
                        (None, None) => {
                            left_unit.text_range.start.cmp(&right_unit.text_range.start)
                        }
                        _ => left.cmp(right),
                    }
                })
        });
        for (visual_index, unit_index) in visual_order.into_iter().enumerate() {
            units[unit_index].visual_order_index = visual_index;
        }

        let mut prefix_advances = Vec::<f32>::with_capacity(units.len() + 1);
        prefix_advances.push(0.0);
        for unit in &units {
            prefix_advances.push(prefix_advances.last().copied().unwrap_or(0.0) + unit.advance);
        }
        let legal_split_boundaries = units
            .iter()
            .enumerate()
            .filter_map(|(index, unit)| unit.can_split_after.then_some(index + 1))
            .collect::<Vec<_>>();
        let first_line = line_index == 0;
        let range_advance = |start: usize, end: usize, first_line: bool| {
            if start >= end {
                return 0.0;
            }
            if end - start == 1 {
                return if first_line {
                    units[start].first_line_edges_advance
                } else {
                    units[start].line_edges_advance
                };
            }
            let first = &units[start];
            let last = &units[end - 1];
            let start_advance = if first_line {
                first.first_line_start_advance
            } else {
                first.line_start_advance
            };
            prefix_advances[end] - prefix_advances[start] + start_advance - first.advance
                + last.line_end_advance
                - last.advance
        };
        let min_content_advance = units
            .iter()
            .enumerate()
            .map(|(index, unit)| {
                if first_line && index == 0 {
                    unit.first_line_edges_advance
                } else {
                    unit.line_edges_advance
                }
            })
            .fold(0.0, f32::max);
        let max_content_advance = if units.is_empty() {
            0.0
        } else if units.len() == 1 {
            range_advance(0, 1, first_line)
        } else {
            let mut best = range_advance(0, units.len(), first_line);
            for split in legal_split_boundaries
                .iter()
                .copied()
                .filter(|split| *split > 0 && *split < units.len())
            {
                let width = range_advance(0, split, first_line).max(range_advance(
                    split,
                    units.len(),
                    false,
                ));
                best = best.min(width);
            }
            best
        };
        segments.push(crate::node::InlineNoteSegment {
            line_index,
            text_range: line.text_range(),
            line_height: line.metrics().line_height,
            run_spans,
            min_content_advance,
            max_content_advance,
            nonnegative_advances: units.iter().all(|unit| {
                unit.advance >= 0.0
                    && unit.line_start_advance >= 0.0
                    && unit.line_start_hanging_advance >= 0.0
                    && unit.line_end_advance >= 0.0
                    && unit.line_end_hanging_advance >= 0.0
                    && unit.line_end_allow_hanging_advance >= 0.0
                    && unit.line_end_last_hanging_advance >= 0.0
                    && unit.line_edges_advance >= 0.0
                    && unit.line_edges_start_hanging_advance >= 0.0
                    && unit.line_edges_hanging_advance >= 0.0
                    && unit.line_edges_allow_hanging_advance >= 0.0
                    && unit.line_edges_last_hanging_advance >= 0.0
                    && unit.first_line_start_advance >= 0.0
                    && unit.first_line_start_hanging_advance >= 0.0
                    && unit.first_line_edges_advance >= 0.0
                    && unit.first_line_edges_hanging_advance >= 0.0
                    && unit.first_line_edges_allow_hanging_advance >= 0.0
                    && unit.first_line_edges_last_hanging_advance >= 0.0
                    && unit.first_line_edges_start_hanging_advance >= 0.0
            }),
            units,
            prefix_advances,
            legal_split_boundaries,
        });
    }

    segments
}

pub(crate) fn build_inline_layout_into(
    nodes: &crate::NodeTree,
    layout_ctx: &mut LayoutContext<TextBrush>,
    font_ctx: &mut FontContext,
    text_layout: &mut TextLayout,
    scale: f32,
    inline_context_root_node_id: NodeId,
) {
    let note_nodes = collect_inline_note_nodes(nodes, inline_context_root_node_id);
    let mut inline_notes = Vec::with_capacity(note_nodes.len());
    for note_node_id in note_nodes {
        let mut note_layout = TextLayout::default();
        build_inline_layout_into_inner(
            nodes,
            layout_ctx,
            font_ctx,
            &mut note_layout,
            scale,
            note_node_id,
            Some(note_node_id),
            &[],
            None,
            None,
            None,
        );
        if note_layout.text.is_empty() && note_layout.layout.inline_boxes().len() == 0 {
            continue;
        }
        #[cfg(feature = "writing-mode")]
        {
            let note_node = &nodes[note_node_id];
            let writing_mode = note_node.writing_mode();
            note_layout.layout.set_vertical(writing_mode.is_vertical());
            if writing_mode.is_vertical() {
                let orientation = note_node
                    .primary_styles()
                    .map(|style| stylo_to_parley::text_orientation(style.clone_text_orientation()))
                    .unwrap_or(parley::TextOrientation::Mixed);
                note_layout
                    .layout
                    .apply_vertical_shaping_compatibility(&note_layout.text, orientation);
            }
        }
        note_layout
            .layout
            .clear_advances(&note_layout.text, &note_layout.ruby_ranges);
        note_layout.layout.break_all_lines(None);
        let note_writing_mode = nodes[note_node_id].writing_mode();
        note_layout.ruby_placements = super::inline::resolve_ruby_placements(
            &note_layout.layout,
            &note_layout.ruby_pairs,
            note_writing_mode
                .is_vertical()
                .then_some(!note_writing_mode.is_vertical_lr()),
        );
        let segments = inline_note_segments(
            &note_layout.layout,
            &note_layout.text,
            &note_layout.ruby_ranges,
        );
        let strut_line_height = note_layout
            .layout
            .root_span_size_and_line_height()
            .map(|(_, line_height)| line_height)
            .or_else(|| segments.first().map(|segment| segment.line_height))
            .unwrap_or(0.0);
        let (strut_over, strut_under) = note_layout
            .layout
            .root_span_line_box_extents()
            .unwrap_or((strut_line_height, 0.0));
        #[cfg(feature = "writing-mode")]
        let vertical_text_orientation = {
            let note_node = &nodes[note_node_id];
            note_node.writing_mode().is_vertical().then(|| {
                note_node
                    .primary_styles()
                    .map(|style| stylo_to_parley::text_orientation(style.clone_text_orientation()))
                    .unwrap_or(parley::TextOrientation::Mixed)
            })
        };
        #[cfg(not(feature = "writing-mode"))]
        let vertical_text_orientation = None;
        let min_content_advance = segments
            .iter()
            .map(|segment| segment.min_content_advance)
            .fold(0.0, f32::max);
        let max_content_advance = segments
            .iter()
            .map(|segment| segment.max_content_advance)
            .fold(0.0, f32::max)
            .max(min_content_advance);
        let unit_count = segments
            .iter()
            .map(|segment| segment.units.len())
            .sum::<usize>();
        let slot_count = unit_count.saturating_add(segments.len()).max(1);
        inline_notes.push(crate::node::InlineNoteSource {
            node_id: note_node_id,
            text: note_layout.text,
            layout: note_layout.layout,
            ruby_ranges: note_layout.ruby_ranges,
            ruby_pairs: note_layout.ruby_pairs,
            ruby_placements: note_layout.ruby_placements,
            emphasis_ranges: note_layout.emphasis_ranges,
            segments,
            strut_line_height,
            strut_over,
            strut_under,
            vertical_text_orientation,
            min_content_advance,
            max_content_advance,
            has_following_content: false,
            box_edges: crate::node::InlineNoteBoxEdges::default(),
            slot_count,
        });
    }

    let interline_nodes = collect_interline_note_nodes(nodes, inline_context_root_node_id);
    if !interline_nodes.is_empty() {
        let mut stream_layout = TextLayout::default();
        build_inline_layout_into_inner(
            nodes,
            layout_ctx,
            font_ctx,
            &mut stream_layout,
            scale,
            inline_context_root_node_id,
            None,
            &[],
            Some(&interline_nodes),
            None,
            None,
        );
        #[cfg(feature = "writing-mode")]
        {
            let body_node = &nodes[inline_context_root_node_id];
            let writing_mode = body_node.writing_mode();
            stream_layout
                .layout
                .set_vertical(writing_mode.is_vertical());
            if writing_mode.is_vertical() {
                let orientation = body_node
                    .primary_styles()
                    .map(|style| stylo_to_parley::text_orientation(style.clone_text_orientation()))
                    .unwrap_or(parley::TextOrientation::Mixed);
                stream_layout
                    .layout
                    .apply_vertical_shaping_compatibility(&stream_layout.text, orientation);
            }
        }
        stream_layout
            .layout
            .clear_advances(&stream_layout.text, &stream_layout.ruby_ranges);

        let mut marker_text_indices = vec![None; interline_nodes.len() + 1];
        let mut content_boxes = Vec::new();
        for inline_box in stream_layout.layout.inline_boxes() {
            if let Some(marker) = interline_marker_index(inline_box.id, interline_nodes.len()) {
                marker_text_indices[marker] = Some(inline_box.index);
            } else if matches!(
                inline_box.kind,
                InlineBoxKind::InFlow | InlineBoxKind::CustomInFlowCentered
            ) {
                content_boxes.push(inline_box.index);
            }
        }
        for index in &mut marker_text_indices {
            if index.is_none() {
                *index = Some(stream_layout.text.len());
            }
        }
        let marker_text_indices = marker_text_indices
            .into_iter()
            .map(Option::unwrap)
            .collect::<Vec<_>>();
        let mut sources = Vec::with_capacity(interline_nodes.len());
        for (source_index, note_node_id) in interline_nodes.iter().copied().enumerate() {
            let text_range =
                marker_text_indices[source_index]..marker_text_indices[source_index + 1];
            let note_style = nodes[note_node_id].primary_styles();
            let end_anchored = note_style.as_ref().is_some_and(|style| {
                style.clone__hutu_note_anchor()
                    == stylo_to_parley::stylo::HutuNoteAnchor::End
            });
            let font_size = note_style
                .as_ref()
                .map(|style| style.get_font().font_size.computed_size().px() * scale)
                .unwrap_or(0.0);
            let strut_line_height = note_style
                .as_ref()
                .map(|style| {
                    let font_size_css = style.get_font().font_size.computed_size().px();
                    let line_height = match style.get_font().line_height {
                        stylo_to_parley::stylo::LineHeight::Normal => font_size_css * 1.2,
                        stylo_to_parley::stylo::LineHeight::Number(number) => {
                            font_size_css * number.0
                        }
                        stylo_to_parley::stylo::LineHeight::Length(length) => length.0.px(),
                    };
                    line_height * scale
                })
                .unwrap_or(font_size * 1.2);
            let active = !text_range.is_empty()
                || content_boxes
                    .iter()
                    .any(|index| text_range.start <= *index && *index <= text_range.end);
            #[cfg(feature = "writing-mode")]
            let vertical_text_orientation = nodes[inline_context_root_node_id]
                .writing_mode()
                .is_vertical()
                .then(|| {
                    nodes[inline_context_root_node_id]
                        .primary_styles()
                        .map(|style| {
                            stylo_to_parley::text_orientation(style.clone_text_orientation())
                        })
                        .unwrap_or(parley::TextOrientation::Mixed)
                });
            #[cfg(not(feature = "writing-mode"))]
            let vertical_text_orientation = None;
            sources.push(crate::node::InterlineNoteSource {
                node_id: note_node_id,
                text_range,
                active,
                end_anchored,
                strut_line_height,
                strut_over: strut_line_height,
                strut_under: 0.0,
                font_size,
                vertical_text_orientation,
            });
        }
        if sources.iter().any(|source| source.active) {
            text_layout.interline = Some(crate::node::InterlineNoteStream {
                text: stream_layout.text,
                layout: stream_layout.layout,
                ruby_ranges: stream_layout.ruby_ranges,
                ruby_pairs: stream_layout.ruby_pairs,
                ruby_placements: stream_layout.ruby_placements,
                emphasis_ranges: stream_layout.emphasis_ranges,
                sources,
            });
        }
    }

    build_inline_layout_into_inner(
        nodes,
        layout_ctx,
        font_ctx,
        text_layout,
        scale,
        inline_context_root_node_id,
        None,
        &inline_notes,
        None,
        None,
        None,
    );
    let mut assigned = std::collections::HashSet::new();
    let source_intrinsics: std::collections::HashMap<_, _> = inline_notes
        .iter()
        .map(|source| {
            (
                source.node_id.as_u64(),
                (source.min_content_advance, source.max_content_advance),
            )
        })
        .collect();
    let intrinsic_widths: Vec<_> = text_layout
        .layout
        .inline_boxes()
        .enumerate()
        .filter_map(|(index, inline_box)| {
            if inline_box.kind != InlineBoxKind::CustomInFlow || !assigned.insert(inline_box.id) {
                return None;
            }
            let (min, max) = *source_intrinsics.get(&inline_box.id)?;
            Some((index, min, max))
        })
        .collect();
    for (index, min, max) in intrinsic_widths {
        text_layout
            .layout
            .set_inline_box_intrinsic_widths(index, min, max);
    }
    text_layout.inline_notes = inline_notes;
    text_layout.inline_note_fragments = vec![None; text_layout.layout.inline_boxes().len()];
}

pub(crate) fn build_margin_note_content_layout(
    nodes: &crate::NodeTree,
    layout_ctx: &mut LayoutContext<TextBrush>,
    font_ctx: &mut FontContext,
    note_node_id: NodeId,
    scale: f32,
    vertical: bool,
    base_direction: parley::BaseDirection,
) -> TextLayout {
    let mut text_layout = TextLayout::default();
    build_inline_layout_into_inner(
        nodes,
        layout_ctx,
        font_ctx,
        &mut text_layout,
        scale,
        note_node_id,
        Some(note_node_id),
        &[],
        None,
        Some(vertical),
        Some(base_direction),
    );
    text_layout
}

fn build_inline_layout_into_inner(
    nodes: &crate::NodeTree,
    layout_ctx: &mut LayoutContext<TextBrush>,
    font_ctx: &mut FontContext,
    text_layout: &mut TextLayout,
    scale: f32,
    inline_context_root_node_id: NodeId,
    note_root: Option<NodeId>,
    note_sources: &[crate::node::InlineNoteSource],
    interline_note_nodes: Option<&[NodeId]>,
    forced_vertical: Option<bool>,
    forced_base_direction: Option<parley::BaseDirection>,
) {
    // Get the inline context's root node's text styles
    let root_node = &nodes[inline_context_root_node_id];
    let context_root_style = root_node.primary_styles().or_else(|| {
        root_node
            .parent
            .and_then(|parent_id| nodes[parent_id].primary_styles())
    });
    let body_vertical = context_root_style
        .as_deref()
        .is_some_and(|style| style.writing_mode.is_vertical());
    let body_sideways = context_root_style
        .as_deref()
        .is_some_and(|style| style.writing_mode.is_sideways());
    // Set both modes before shaping, including when reusing a layout whose
    // writing mode changed. The builder's reset preserves these flags.
    let vertical_layout = forced_vertical.unwrap_or(body_vertical);
    text_layout.layout.set_vertical(vertical_layout);
    text_layout.layout.set_sideways(vertical_layout && body_sideways);
    let root_node_style = match interline_note_nodes.and_then(|notes| notes.first()) {
        Some(note_id) => nodes[*note_id].primary_styles(),
        None => root_node.primary_styles().or_else(|| {
            root_node
                .parent
                .and_then(|parent_id| nodes[parent_id].primary_styles())
        }),
    };

    let parley_style = root_node_style
        .as_ref()
        .map(|s| stylo_to_parley::style(inline_context_root_node_id, s, false))
        .unwrap_or_else(|| parley::TextStyle {
            white_space_collapse: WhiteSpaceCollapse::Collapse,
            ..Default::default()
        });

    // Create a parley tree builder
    let mut builder = layout_ctx.tree_builder(font_ctx, scale, true, &parley_style);
    if let Some(base_direction) = forced_base_direction {
        builder.set_base_direction(base_direction);
    } else if let Some(style) = context_root_style.as_deref() {
        builder.set_base_direction(stylo_to_parley::base_direction(
            style.clone_direction(),
            style.clone_unicode_bidi(),
        ));
    }

    let text_transform = root_node_style
        .as_deref()
        .map(|s| CaseTransform::from_style(s))
        .unwrap_or(CaseTransform::NONE);

    if let Some(note_nodes) = interline_note_nodes {
        let mut ruby = RubyBuild::default();
        let mut text_transformer = TextTransformer::default();
        for (source_index, note_node_id) in note_nodes.iter().copied().enumerate() {
            builder.push_inline_box(InlineBox {
                id: interline_marker_id(source_index),
                kind: InlineBoxKind::CustomInFlow,
                index: 0,
                width: 0.0,
                height: 0.0,
                baseline: None,
                vertical_align: parley::VerticalAlign::BASELINE,
            });
            build_inline_layout_recursive(
                &mut builder,
                &mut text_transformer,
                nodes,
                note_node_id,
                &text_transform,
                &mut ruby,
                scale,
                Some(note_node_id),
                note_sources,
                Some(body_vertical),
            );
        }
        builder.push_inline_box(InlineBox {
            id: interline_marker_id(note_nodes.len()),
            kind: InlineBoxKind::InlineEdge,
            index: 0,
            width: 0.0,
            height: 0.0,
            baseline: None,
            vertical_align: parley::VerticalAlign::BASELINE,
        });
        text_layout.text = builder.build_into(&mut text_layout.layout);
        text_layout.ruby_ranges = ruby.ranges;
        text_layout.ruby_pairs = ruby.pairs;
        text_layout.emphasis_ranges = ruby.emphasis;
        return;
    }

    // Render position-inside list items
    if let Some(ListItemLayout {
        marker,
        position: ListItemLayoutPosition::Inside,
        marker_style,
    }) = root_node
        .element_data()
        .and_then(|el| el.list_item_data.as_deref())
    {
        let mut marker_parley_style = marker_style
            .as_deref()
            .map(|style| stylo_to_parley::style(inline_context_root_node_id, style, false))
            .unwrap_or_else(|| parley_style.clone());
        if let Some(style) = marker_style.as_deref() {
            use crate::util::ToColorColor as _;
            marker_parley_style.brush.color =
                Some(style.get_inherited_text().color.as_color_color());
        }
        match marker {
            // Bullet glyphs live in the bundled bullet font. The position-outside
            // path already asks for it; without the same span here a marker like
            // disclosure-closed (U+25B8) falls back to the element's own font and
            // renders as a missing glyph.
            Marker::Char(char) => {
                let mut marker_parley_style = marker_parley_style;
                marker_parley_style.font_family = BULLET_FONT_FAMILY.into();
                builder.push_style_span(marker_parley_style);
                builder.push_text(&format!("{char} "));
                builder.pop_style_span();
            }
            Marker::String(str) if marker_style.is_some() => {
                builder.push_style_span(marker_parley_style);
                builder.push_text(str);
                builder.pop_style_span();
            }
            Marker::String(str) => builder.push_text(str),
        }
    };
    // The marker is a separate box, so words in the content don't continue from it.
    let mut ruby = RubyBuild::default();
    let mut text_transformer = TextTransformer::default();
    text_transformer.word_break(&builder);

    if let Some(before_id) = root_node.before() {
        build_inline_layout_recursive(
            &mut builder,
            &mut text_transformer,
            nodes,
            before_id,
            &text_transform,
            &mut ruby,
            scale,
            note_root,
            note_sources,
            forced_vertical,
        );
    }
    for child_id in root_node.children.iter().copied() {
        build_inline_layout_recursive(
            &mut builder,
            &mut text_transformer,
            nodes,
            child_id,
            &text_transform,
            &mut ruby,
            scale,
            note_root,
            note_sources,
            forced_vertical,
        );
    }
    if let Some(after_id) = root_node.after() {
        build_inline_layout_recursive(
            &mut builder,
            &mut text_transformer,
            nodes,
            after_id,
            &text_transform,
            &mut ruby,
            scale,
            note_root,
            note_sources,
            forced_vertical,
        );
    }

    text_layout.text = builder.build_into(&mut text_layout.layout);
    text_layout.ruby_ranges = ruby.ranges;
    text_layout.ruby_pairs = ruby.pairs;
    text_layout.emphasis_ranges = ruby.emphasis;

    /// Walk one node, recording the byte range of a ruby annotation's text around it.
    fn build_inline_layout_recursive(
        builder: &mut TreeBuilder<TextBrush>,
        text_transformer: &mut TextTransformer,
        nodes: &crate::NodeTree,
        node_id: NodeId,
        parent_text_transform: &CaseTransform,
        ruby: &mut RubyBuild,
        scale: f32,
        note_root: Option<NodeId>,
        note_sources: &[crate::node::InlineNoteSource],
        forced_vertical: Option<bool>,
    ) {
        let element_name = nodes[node_id]
            .element_data()
            .map(|element| element.name.local.as_ref());
        let is_ruby = element_name == Some("ruby");
        let is_annotation_container = matches!(element_name, Some("rt" | "rtc"));
        let capture_annotation = is_annotation_container && ruby.annotation_depth == 0;
        let annotation_start = capture_annotation.then(|| builder.text().len());
        let annotation_position = capture_annotation.then(|| {
            nodes[node_id]
                .primary_styles()
                .map(|styles| styles.get_inherited_text().ruby_position)
                .or_else(|| ruby.containers.last().map(|container| container.position))
                .unwrap_or(RubyPosition::AlternateOver)
        });
        let annotation_level = if capture_annotation {
            ruby.containers.last_mut().map_or(0, |container| {
                if element_name == Some("rtc") {
                    let level = container.next_annotation_level;
                    container.next_annotation_level += 1;
                    level
                } else if let Some(level) = container.implicit_annotation_level {
                    level
                } else {
                    let level = container.next_annotation_level;
                    container.next_annotation_level += 1;
                    container.implicit_annotation_level = Some(level);
                    level
                }
            })
        } else {
            0
        };

        if is_ruby {
            let position = nodes[node_id]
                .primary_styles()
                .map(|styles| styles.get_inherited_text().ruby_position)
                .unwrap_or(RubyPosition::AlternateOver);
            ruby.containers.push(RubyBuildContainer {
                position,
                pending_base: Vec::new(),
                last_base: Vec::new(),
                next_annotation_level: 0,
                implicit_annotation_level: None,
            });
        }
        if is_annotation_container {
            ruby.annotation_depth += 1;
        }

        build_inline_layout_node(
            builder,
            text_transformer,
            nodes,
            node_id,
            parent_text_transform,
            ruby,
            scale,
            note_root,
            note_sources,
            forced_vertical,
        );

        if is_annotation_container {
            ruby.annotation_depth -= 1;
        }
        if let Some(start) = annotation_start {
            let range = start..builder.text().len();
            ruby.ranges.push(range.clone());
            ruby.record_annotation(
                range,
                annotation_level,
                annotation_position.unwrap_or(RubyPosition::AlternateOver),
            );
        }
        if is_ruby {
            ruby.containers.pop();
        }
    }

    fn build_inline_layout_node(
        builder: &mut TreeBuilder<TextBrush>,
        text_transformer: &mut TextTransformer,
        nodes: &crate::NodeTree,
        node_id: NodeId,
        parent_text_transform: &CaseTransform,
        ruby: &mut RubyBuild,
        scale: f32,
        note_root: Option<NodeId>,
        note_sources: &[crate::node::InlineNoteSource],
        forced_vertical: Option<bool>,
    ) {
        let node = &nodes[node_id];

        let style = node.primary_styles();
        let style = style.as_ref();

        let text_transform = style
            .map(|s| CaseTransform::from_style(s))
            .unwrap_or(CaseTransform::NONE);

        let inside_inline_note = note_root.is_some_and(|root| {
            nodes[root].primary_styles().is_some_and(|style| {
                style.clone__hutu_note_placement()
                    == stylo_to_parley::stylo::HutuNotePlacement::Inline
            })
        });
        let note_root_is_interline = note_root.is_some_and(|root| {
            nodes[root].primary_styles().is_some_and(|style| {
                style.clone__hutu_note_placement()
                    == stylo_to_parley::stylo::HutuNotePlacement::Interline
            })
        });
        let is_margin_note = style.is_some_and(|style| {
            style.clone__hutu_note_placement() == stylo_to_parley::stylo::HutuNotePlacement::Margin
        }) && !is_inside_ruby(nodes, node_id);
        let is_hidden = style.is_some_and(|style| {
            let display = style.clone_display();
            matches!(display.inside(), DisplayInside::None)
                || matches!(display.outside(), DisplayOutside::None)
        });
        if is_margin_note && is_hidden {
            return;
        }
        if is_margin_note {
            if note_root.is_none() {
                builder.push_inline_box(InlineBox {
                    id: node_id.as_u64(),
                    kind: InlineBoxKind::Anchor,
                    index: 0,
                    width: 0.0,
                    height: 0.0,
                    baseline: None,
                    vertical_align: parley::VerticalAlign::BASELINE,
                });
                return;
            }
            if inside_inline_note {
                builder.push_inline_box(InlineBox {
                    id: node_id.as_u64(),
                    kind: InlineBoxKind::InlineEdge,
                    index: 0,
                    width: 0.0,
                    height: 0.0,
                    baseline: None,
                    vertical_align: parley::VerticalAlign::BASELINE,
                });
                return;
            }
            if note_root_is_interline {
                builder.push_inline_box(InlineBox {
                    id: node_id.as_u64(),
                    kind: InlineBoxKind::Anchor,
                    index: 0,
                    width: 0.0,
                    height: 0.0,
                    baseline: None,
                    vertical_align: parley::VerticalAlign::BASELINE,
                });
                return;
            }
        }
        if inside_inline_note
            && style.is_some_and(|style| {
                style.clone__hutu_note_placement()
                    == stylo_to_parley::stylo::HutuNotePlacement::Interline
            })
        {
            builder.push_inline_box(InlineBox {
                id: node_id.as_u64(),
                kind: InlineBoxKind::InlineEdge,
                index: 0,
                width: 0.0,
                height: 0.0,
                baseline: None,
                vertical_align: parley::VerticalAlign::BASELINE,
            });
            return;
        }

        if note_root.is_none()
            && matches!(&node.data, NodeData::Element(_))
            && style.is_some_and(|style| {
                style.clone__hutu_note_placement()
                    == stylo_to_parley::stylo::HutuNotePlacement::Interline
            })
        {
            builder.push_inline_box(InlineBox {
                id: node_id.as_u64(),
                kind: InlineBoxKind::Anchor,
                index: 0,
                width: 0.0,
                height: 0.0,
                baseline: None,
                vertical_align: parley::VerticalAlign::BASELINE,
            });
            return;
        }

        if note_root.is_none()
            && note_sources.iter().any(|note| note.node_id == node_id)
            && matches!(&node.data, NodeData::Element(_))
            && style.is_some_and(|style| {
                style.clone__hutu_note_placement()
                    == stylo_to_parley::stylo::HutuNotePlacement::Inline
            })
        {
            let display = node.display_style().unwrap_or(Display::inline());
            if !matches!(display.outside(), DisplayOutside::None)
                && !matches!(display.inside(), DisplayInside::None)
            {
                if let Some(note) = note_sources.iter().find(|note| note.node_id == node_id) {
                    for _ in 0..note.slot_count {
                        builder.push_inline_box(InlineBox {
                            id: node_id.as_u64(),
                            kind: InlineBoxKind::CustomInFlow,
                            index: 0,
                            width: 0.0,
                            height: 0.0,
                            baseline: None,
                            vertical_align: parley::VerticalAlign::BASELINE,
                        });
                    }
                    for nested in collect_interline_note_nodes(nodes, node_id) {
                        builder.push_inline_box(InlineBox {
                            id: nested.as_u64(),
                            kind: InlineBoxKind::Anchor,
                            index: 0,
                            width: 0.0,
                            height: 0.0,
                            baseline: None,
                            vertical_align: parley::VerticalAlign::BASELINE,
                        });
                    }
                }
            }
            return;
        }

        match &node.data {
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                // if the input type is hidden, hide it
                if *element_data.name.local == *"input" {
                    if let Some("hidden") = element_data.attr(local_name!("type")) {
                        return;
                    }
                }

                let mut display = node.display_style().unwrap_or(Display::inline());
                if note_root == Some(node_id)
                    && !matches!(display.outside(), DisplayOutside::None)
                    && !matches!(display.inside(), DisplayInside::None)
                {
                    display = Display::inline();
                }
                let position = style
                    .map(|s| s.clone_position())
                    .unwrap_or(PositionProperty::Static);
                let float = style.map(|s| s.clone_float()).unwrap_or(Float::None);
                let box_kind = if note_root == Some(node_id) {
                    InlineBoxKind::InFlow
                } else if position.is_absolutely_positioned() {
                    InlineBoxKind::OutOfFlow
                } else if float.is_floating() {
                    InlineBoxKind::CustomOutOfFlow
                } else {
                    InlineBoxKind::InFlow
                };

                match (display.outside(), display.inside()) {
                    (DisplayOutside::None, DisplayInside::None) => {
                        // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        let whitespace = style.map(|s| {
                            [
                                parley::StyleProperty::WhiteSpaceCollapse(
                                    stylo_to_parley::white_space_collapse(
                                        s.clone_white_space_collapse(),
                                    ),
                                ),
                                parley::StyleProperty::TextWrapMode(
                                    stylo_to_parley::text_wrap_mode(s.clone_text_wrap_mode()),
                                ),
                            ]
                        });
                        builder.push_style_modification_span(
                            whitespace
                                .as_ref()
                                .map_or(&[][..], |styles| styles.as_slice()),
                        );
                        for child_id in node.children.iter().copied() {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            build_inline_layout_recursive(
                                builder,
                                text_transformer,
                                nodes,
                                child_id,
                                &text_transform,
                                ruby,
                                scale,
                                note_root,
                                note_sources,
                                forced_vertical,
                            );
                        }
                        builder.pop_style_span();
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow) => {
                        let tag_name = &element_data.name.local;

                        if is_inline_box_element(tag_name) {
                            if box_kind == InlineBoxKind::InFlow {
                                text_transformer.word_break(builder);
                            }
                            builder.push_inline_box(InlineBox {
                                id: node_id.as_u64(),
                                kind: box_kind,
                                // Overridden by push_inline_box method
                                index: 0,
                                // Width and height are set during layout
                                width: 0.0,
                                height: 0.0,
                                baseline: None,
                                vertical_align: node
                                    .primary_styles()
                                    .map(|s| stylo_to_parley::vertical_align(&s))
                                    .unwrap_or_default(),
                            });
                        } else if *tag_name == local_name!("br") {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            // TODO: update span id for br spans
                            builder.push_style_modification_span(&[
                                parley::StyleProperty::WhiteSpaceCollapse(
                                    WhiteSpaceCollapse::Preserve,
                                ),
                            ]);
                            builder.push_text("\n");
                            ruby.text_len += 1;
                            builder.pop_style_span();
                            text_transformer.word_break(builder);
                        } else {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            let mut style = node
                                .primary_styles()
                                .map(|s| stylo_to_parley::style(node.id, &s, true))
                                .unwrap_or_else(|| parley::TextStyle {
                                    white_space_collapse: WhiteSpaceCollapse::Collapse,
                                    ..Default::default()
                                });
                            if let Some(vertical) = forced_vertical {
                                force_writing_mode_features(&mut style, vertical);
                            }

                            let (start_margin, end_margin) = node
                                .primary_styles()
                                .map(|s| stylo_to_parley::inline_margins(&s))
                                .unwrap_or_default();
                            let push_margin = |builder: &mut TreeBuilder<TextBrush>, width: f32| {
                                if width != 0.0 {
                                    builder.push_inline_box(InlineBox {
                                        id: node_id.as_u64(),
                                        kind: InlineBoxKind::InlineEdge,
                                        index: 0,
                                        width,
                                        height: 0.0,
                                        baseline: None,
                                        vertical_align: parley::VerticalAlign::BASELINE,
                                    });
                                }
                            };
                            push_margin(builder, start_margin);

                            let hang_boundary = node.children.is_empty()
                                && node.before().is_none()
                                && node.after().is_none()
                                && node.primary_styles().is_some_and(|s| {
                                    let (start, end) = stylo_to_parley::hanging_insets(&s, true);
                                    start || end
                                });
                            if hang_boundary {
                                builder.push_inline_box(InlineBox {
                                    id: node_id.as_u64(),
                                    kind: InlineBoxKind::HangBoundary,
                                    index: 0,
                                    width: 0.0,
                                    height: 0.0,
                                    baseline: None,
                                    vertical_align: parley::VerticalAlign::BASELINE,
                                });
                            }

                            builder.push_style_span(style);

                            if let Some(before_id) = node.before() {
                                build_inline_layout_recursive(
                                    builder,
                                    text_transformer,
                                    nodes,
                                    before_id,
                                    &text_transform,
                                    ruby,
                                    scale,
                                    note_root,
                                    note_sources,
                                    forced_vertical,
                                );
                            }

                            for child_id in node.children.iter().copied() {
                                build_inline_layout_recursive(
                                    builder,
                                    text_transformer,
                                    nodes,
                                    child_id,
                                    &text_transform,
                                    ruby,
                                    scale,
                                    note_root,
                                    note_sources,
                                    forced_vertical,
                                );
                            }
                            if let Some(after_id) = node.after() {
                                build_inline_layout_recursive(
                                    builder,
                                    text_transformer,
                                    nodes,
                                    after_id,
                                    &text_transform,
                                    ruby,
                                    scale,
                                    note_root,
                                    note_sources,
                                    forced_vertical,
                                );
                            }

                            push_margin(builder, end_margin);
                            builder.pop_style_span();
                        }
                    }
                    // Inline box
                    (_, _) => {
                        if box_kind == InlineBoxKind::InFlow {
                            text_transformer.word_break(builder);
                        }
                        builder.push_inline_box(InlineBox {
                            id: node_id.as_u64(),
                            kind: box_kind,
                            // Overridden by push_inline_box method
                            index: 0,
                            // Width and height are set during layout
                            width: 0.0,
                            height: 0.0,
                            baseline: None,
                            vertical_align: node
                                .primary_styles()
                                .map(|s| stylo_to_parley::vertical_align(&s))
                                .unwrap_or_default(),
                        });
                    }
                };
            }
            NodeData::Text(data) => {
                // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                // dbg!(&data.content);

                let text =
                    text_transformer.transform(&data.content, parent_text_transform, builder);
                // A text node has no computed style of its own; the emphasis it draws is the
                // one its parent element inherits.
                let inherited = node
                    .parent
                    .and_then(|parent| nodes[parent].primary_styles());
                let emphasis_style = inherited.as_deref();
                let emphasis = emphasis_style
                    .filter(|style| !style.clone_display().is_contents())
                    .and_then(|style| emphasis_char(style));
                let Some(mark) = emphasis else {
                    let start = builder.text().len();
                    builder.push_text(text);
                    let end = builder.text().len();
                    ruby.record_base_range(start..end);
                    ruby.text_len += text.len();
                    return;
                };

                // `text-emphasis` puts a mark over every character of the box. The mark is
                // shaped like text at half the size, in its own span so the shaper picks the
                // font for it, and its bytes are recorded as annotation text: it takes no room
                // in the line and is drawn over the character it belongs to.
                let size = emphasis_style
                    .map(|style| style.get_font().font_size.computed_size().px())
                    .unwrap_or(16.0)
                    * scale;
                // `text-emphasis-color` inherits too; `currentColor` is the text's own colour.
                let emphasis_color = emphasis_style.map(|style| {
                    use crate::util::ToColorColor as _;
                    let itext = style.get_inherited_text();
                    itext
                        .text_emphasis_color
                        .resolve_to_absolute(&itext.color)
                        .as_color_color()
                });
                // Emphasis marks are not drawn for punctuation (CSS Text Decoration 3 5.4):
                // a comma or a bracket would collect a dot for no reason.
                let category = icu_properties::CodePointMapData::<
                    icu_properties::props::GeneralCategory,
                >::new();
                for character in text.chars() {
                    let mut scratch = [0u8; 4];
                    let piece = character.encode_utf8(&mut scratch);
                    let start = builder.text().len();
                    builder.push_text(piece);
                    let end = builder.text().len();
                    ruby.record_base_range(start..end);
                    ruby.text_len += piece.len();
                    use icu_properties::props::GeneralCategory as Category;
                    if character.is_whitespace()
                        || matches!(
                            category.get(character),
                            Category::ConnectorPunctuation
                                | Category::DashPunctuation
                                | Category::OpenPunctuation
                                | Category::ClosePunctuation
                                | Category::InitialPunctuation
                                | Category::FinalPunctuation
                                | Category::OtherPunctuation
                        )
                    {
                        continue;
                    }

                    let mut scratch = [0u8; 4];
                    let mark = mark.encode_utf8(&mut scratch);
                    builder.push_style_modification_span(&[parley::StyleProperty::FontSize(
                        size * 0.5,
                    )]);
                    let start = builder.text().len();
                    builder.push_text(mark);
                    builder.pop_style_span();
                    let end = builder.text().len();
                    ruby.ranges.push(start..end);
                    if let Some(color) = emphasis_color {
                        ruby.emphasis.push((start..end, color));
                    }
                }
            }
            NodeData::Comment { .. } => {
                // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            }
            NodeData::Document(_) => unreachable!(),
        }
    }
}
