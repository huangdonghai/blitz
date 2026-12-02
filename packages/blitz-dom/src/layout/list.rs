use blitz_traits::node_id::NodeId;
use markup5ever::local_name;
use parley::FontFamily;
use style::computed_values::list_style_type::T as ListStyleType;
use style::selector_parser::PseudoElement;
use style::shared_lock::StylesheetGuards;
use style::stylist::RuleInclusion;
use style::{
    computed_values::list_style_position::T as ListStylePosition, counter_style::CounterStyle,
};

use crate::{
    BaseDocument,
    layout::counter_style,
    node::{ListItemLayout, ListItemLayoutPosition, Marker},
    stylo_to_parley,
    util::ToColorColor,
};

pub(super) const BULLET_FONT_FAMILY: &str = "Bullet, monospace, sans-serif";

pub(super) fn collect_list_item_children(
    doc: &mut BaseDocument,
    index: &mut i64,
    reversed: bool,
    node_id: NodeId,
) {
    let mut children = doc.nodes[node_id].children.clone();
    if reversed {
        children.reverse();
    }
    for child in children.into_iter() {
        if let Some(layout) = node_list_item_child(doc, child, *index) {
            let node = &mut doc.nodes[child];
            node.element_data_mut().unwrap().list_item_data = Some(Box::new(layout));
            *index += 1;
            collect_list_item_children(doc, index, reversed, child);
        } else {
            // Unset marker in case it was previously set
            let node = &mut doc.nodes[child];
            if let Some(element_data) = node.element_data_mut() {
                element_data.list_item_data = None;
            }
        }
    }
}

// Return a child node which is of display: list-item
fn node_list_item_child(
    doc: &mut BaseDocument,
    child_id: NodeId,
    index: i64,
) -> Option<ListItemLayout> {
    let node = &doc.nodes[child_id];

    // We only care about elements with display: list-item (li's have this automatically)
    if !node
        .primary_styles()
        .is_some_and(|style| style.get_box().display.is_list_item())
    {
        return None;
    }

    //Break on container elements when already in a list
    if node
        .element_data()
        .map(|element_data| {
            matches!(
                element_data.name.local,
                local_name!("ol") | local_name!("ul"),
            )
        })
        .unwrap_or(false)
    {
        return None;
    };

    let styles = node.primary_styles().unwrap();
    let list_style_type = styles.clone_list_style_type();
    let list_style_position = styles.clone_list_style_position();
    let marker = marker_for_style(doc, list_style_type.clone(), index)?;

    // `::marker` is a lazy pseudo-element: Stylo can cascade it, but only when
    // asked. Compute it from the list item's primary style so the marker text
    // follows `li::marker` rather than the item's own style.
    let marker_style = {
        let guard = doc.guard.read();
        let guards = StylesheetGuards::same(&guard);
        doc.stylist.lazily_compute_pseudo_element_style(
            &guards,
            &doc.nodes[child_id],
            &PseudoElement::Marker,
            RuleInclusion::All,
            &styles,
            false,
            None,
        )
    };

    let position = match list_style_position {
        ListStylePosition::Inside => ListItemLayoutPosition::Inside,
        ListStylePosition::Outside => {
            let marker_styles = marker_style.as_deref().unwrap_or(&styles);
            let mut parley_style = stylo_to_parley::style(child_id, marker_styles, false);
            parley_style.brush.color =
                Some(marker_styles.get_inherited_text().color.as_color_color());

            let uses_inherited_font = marker_style
                .as_deref()
                .is_none_or(|marker_style| {
                    marker_style.get_font().font_family == styles.get_font().font_family
                });
            if uses_inherited_font
                && let Some(font_family) = font_for_bullet_style(list_style_type)
            {
                parley_style.font_family = font_family;
            }

            let marker_text = match &marker {
                Marker::Char(char) => char.to_string(),
                Marker::String(str) => str.clone(),
            };

            // The marker must be shaped in the marker's writing mode: setting
            // the flag after shaping leaves horizontal glyph advances behind and
            // lays the marker out as a horizontal run.
            let vertical = marker_styles.writing_mode.is_vertical();
            let mut layout = parley::Layout::default();
            layout.set_vertical(vertical);
            layout.set_sideways(vertical && marker_styles.writing_mode.is_sideways());

            // Create a parley tree builder
            let mut font_ctx = doc.font_ctx.lock().unwrap();
            let mut builder = doc.layout_ctx.tree_builder(
                &mut font_ctx,
                doc.viewport.scale(),
                true,
                &parley_style,
            );
            builder.set_base_direction(stylo_to_parley::base_direction(
                marker_styles.clone_direction(),
                marker_styles.clone_unicode_bidi(),
            ));
            builder.push_text(&marker_text);
            builder.build_into(&mut layout);
            if vertical {
                let orientation =
                    stylo_to_parley::text_orientation(marker_styles.clone_text_orientation());
                layout.apply_vertical_shaping_compatibility(&marker_text, orientation);
            }
            let width = layout.calculate_content_widths().max;
            layout.break_all_lines(Some(width));

            ListItemLayoutPosition::Outside(Box::new(layout))
        }
    };

    Some(ListItemLayout {
        marker,
        position,
        marker_style,
    })
}

// Determine the marker to render for a given list style type
fn marker_for_style(
    doc: &BaseDocument,
    list_style_type: ListStyleType,
    index: i64,
) -> Option<Marker> {
    Some(match list_style_type.0 {
        CounterStyle::None => return None,
        CounterStyle::Name(name) => {
            if let Some(marker) = bullet_marker(&name.0) {
                return Some(marker);
            }
            let style = counter_style::resolve(doc, &name.0)
                .unwrap_or_else(counter_style::decimal_style);
            Marker::String(counter_style::marker_text(&style, index + 1))
        }
        CounterStyle::String(atom_string) => Marker::String(atom_string.as_ref().to_string()),
        CounterStyle::Symbols { ty, ref symbols } => {
            let style = counter_style::symbols_style(ty, symbols);
            Marker::String(counter_style::marker_text(&style, index + 1))
        }
    })
}

fn bullet_marker(name: &str) -> Option<Marker> {
    Some(match name {
        "disc" => Marker::Char('•'),
        "circle" => Marker::Char('◦'),
        "square" => Marker::Char('▪'),
        "disclosure-open" => Marker::Char('▾'),
        "disclosure-closed" => Marker::Char('▸'),
        _ => return None,
    })
}

// Override the font to our specific bullet font when rendering bullets
fn font_for_bullet_style(list_style_type: ListStyleType) -> Option<FontFamily<'static>> {
    if list_style_type.0.is_bullet() {
        return Some(BULLET_FONT_FAMILY.into());
    }

    None
}
