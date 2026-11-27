use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;

use cosmic::Element;
use cosmic::cosmic_theme::Spacing;
use cosmic::iced::core::gradient::Linear;
use cosmic::iced::core::widget::Tree;
use cosmic::iced::core::{
    Alignment, Background, Border, ContentFit, Degrees, Layout, Length, Point, Rectangle, Size,
    layout, overlay,
};
use cosmic::iced::{self, Event, mouse, window};
use cosmic::widget::{
    self, button, column, divider, dropdown, icon, image, layer_container, row, space, svg, text,
};
use cosmic_bg_config::Source;
use cosmic_client_toolkit::toplevel_info::ToplevelInfo;
use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1::State;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;

use crate::app::OutputState;
use crate::fl;
use crate::screenshot::{Choice, Rect, ScreenshotImage};

use super::output_selection::OutputSelection;
use super::rectangle_selection::{DragState, RectangleSelection};

pub struct ScreenshotSelection<'a, Msg> {
    id: cosmic::widget::Id,
    pub choice: Choice,
    pub choices: Vec<Choice>,
    pub output_logical_geo: Vec<Rect>,
    pub choice_labels: Vec<Cow<'a, str>>,
    pub bg_element: Element<'a, Msg>,
    pub fg_element: Element<'a, Msg>,
    pub menu_element: Element<'a, Msg>,
    on_pointer_anchor: Option<Box<dyn Fn(Point) -> Msg + 'a>>,
}

struct WindowGrid {
    columns: usize,
    cell: Size,
    gap: f32,
}

impl WindowGrid {
    fn new(count: usize, available: Size, gap: f32) -> Self {
        let aspect = available.width / available.height.max(1.0);
        let columns = ((count as f32 * aspect / 1.6).sqrt().round() as usize).clamp(1, count);
        let rows = count.div_ceil(columns);
        let gap = gap
            .min(available.width / (2 * columns) as f32)
            .min(available.height / (2 * rows) as f32);
        let cell = Size::new(
            (available.width - gap * (columns - 1) as f32) / columns as f32,
            (available.height - gap * (rows - 1) as f32) / rows as f32,
        );
        Self { columns, cell, gap }
    }

    fn nearest_cell(&self, point: Point, count: usize, width: f32) -> usize {
        let bounds = |slot: usize| {
            let row = slot / self.columns;
            let col = slot % self.columns;
            let row_len = (count - row * self.columns).min(self.columns);
            let row_width = row_len as f32 * (self.cell.width + self.gap) - self.gap;
            Rectangle::new(
                Point::new(
                    (width - row_width) / 2.0 + col as f32 * (self.cell.width + self.gap),
                    row as f32 * (self.cell.height + self.gap),
                ),
                self.cell,
            )
        };
        let distance = |slot| {
            let bounds = bounds(slot);
            let dx = (bounds.x - point.x)
                .max(point.x - bounds.x - bounds.width)
                .max(0.0);
            let dy = (bounds.y - point.y)
                .max(point.y - bounds.y - bounds.height)
                .max(0.0);
            dx * dx + dy * dy
        };
        (0..count)
            .min_by(|a, b| distance(*a).total_cmp(&distance(*b)))
            .unwrap()
    }
}

// children structure depends on current choice
// 1. select window
//   - bg: bg image
//   - grid layout
//     - fg: fg images (windows)
//   - menu
// 2. select output
//   - bg: bg image
//   - rectangle covering hovered output
//     - this should be 2 quads with a hole in the middle, only visible borders
//   - menu
// 3. select rectangle
//  - bg: bg image
//  - rectangle covering selected region
//    - this should include handles for resizing
//    - if it is across multiple outputs, it should be split into multiple rectangles
//  - menu

// for now lets just support selecting the output

impl<'a, Msg> ScreenshotSelection<'a, Msg>
where
    Msg: 'static + Clone,
{
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        choice: Choice,
        image: Option<&ScreenshotImage>,
        can_capture_desktop: bool,
        on_capture: Option<Msg>,
        on_cancel: Msg,
        output: &OutputState,
        window_id: window::Id,
        on_output_change: impl Fn(WlOutput) -> Msg,
        on_choice_change: impl Fn(Choice) -> Msg + 'static + Clone,
        windows: &'a [ToplevelInfo],
        previews: &'a HashMap<ExtForeignToplevelHandleV1, image::Handle>,
        toplevel_chosen: impl Fn(ExtForeignToplevelHandleV1) -> Msg + 'a,
        on_pointer_anchor: impl Fn(window::Id, Point) -> Msg + 'a,
        save_locations: &'a Vec<String>,
        selected_save_location: usize,
        dropdown_selected: impl Fn(usize) -> Msg + 'static + Clone,
        spacing: Spacing,
        dnd_id: u128,
    ) -> Self {
        let space_s = spacing.space_s;
        let space_xs = spacing.space_xs;
        let space_xxs = spacing.space_xxs;

        let output_rect = Rect {
            left: output.logical_pos.0,
            top: output.logical_pos.1,
            right: output.logical_pos.0 + output.logical_size.0 as i32,
            bottom: output.logical_pos.1 + output.logical_size.1 as i32,
        };

        let on_choice_change_clone = on_choice_change.clone();
        let fg_element = match choice {
            Choice::Rectangle(r, drag_state) => RectangleSelection::new(
                output_rect,
                r,
                drag_state,
                window_id,
                dnd_id,
                move |s, r| on_choice_change_clone(Choice::Rectangle(r, s)),
            )
            .into(),
            Choice::Output(_) => OutputSelection::new(
                on_output_change(output.output.clone()),
                on_capture.clone().unwrap(),
            )
            .into(),
            Choice::Window if windows.is_empty() => space::vertical().into(),
            Choice::Window => {
                let inset = f32::from(space_s);
                let anchor = output.screenshot_anchor;
                let active = windows
                    .iter()
                    .position(|window| window.state.contains(&State::Activated));
                layer_container(iced::widget::responsive(move |available| {
                    let grid = WindowGrid::new(windows.len(), available, f32::from(space_xs));
                    let mut order: Vec<_> = (0..windows.len()).collect();
                    if let Some(active) = active {
                        let point = anchor.map_or(
                            Point::new(available.width / 2.0, available.height / 2.0),
                            |point| Point::new(point.x - inset, point.y - inset),
                        );
                        order.swap(
                            active,
                            grid.nearest_cell(point, windows.len(), available.width),
                        );
                    }

                    column::with_children(order.chunks(grid.columns).map(|indices| {
                        row::with_children(indices.iter().map(|&index| {
                            let window = &windows[index];
                            let preview: Element<'_, Msg> =
                                if let Some(handle) = previews.get(&window.foreign_toplevel) {
                                    image::Image::new(handle.clone())
                                        .width(Length::Fill)
                                        .height(Length::Fill)
                                        .content_fit(ContentFit::Contain)
                                        .into()
                                } else {
                                    let title = if window.title.is_empty() {
                                        &window.app_id
                                    } else {
                                        &window.title
                                    };
                                    layer_container(text(title))
                                        .class(cosmic::theme::Container::Card)
                                        .center_x(Length::Fill)
                                        .center_y(Length::Fill)
                                        .padding(space_xs)
                                        .into()
                                };
                            button::custom(preview)
                                .width(Length::Fixed(grid.cell.width))
                                .height(Length::Fixed(grid.cell.height))
                                .padding(0)
                                .class(cosmic::theme::Button::Image)
                                .on_press(toplevel_chosen(window.foreign_toplevel.clone()))
                                .into()
                        }))
                        .spacing(grid.gap)
                        .into()
                    }))
                    .width(Length::Fill)
                    .spacing(grid.gap)
                    .align_x(Alignment::Center)
                    .into()
                }))
                .padding(inset)
                .into()
            }
        };

        let bg_element = match (&choice, image) {
            (Choice::Output(_) | Choice::Rectangle(..), Some(image)) => {
                image::Image::new(image.handle.clone())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into()
            }
            _ => match output.bg_source.clone() {
                Some(Source::Path(path)) => image::Image::new(image::Handle::from_path(path))
                    .content_fit(ContentFit::Cover)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into(),
                Some(Source::Color(color)) => {
                    layer_container(space::horizontal().width(Length::Fill))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .class(cosmic::theme::Container::Custom(Box::new(move |_| {
                            let color = color.clone();
                            widget::container::Style {
                                background: Some(match color {
                                    cosmic_bg_config::Color::Single(c) => Background::Color(
                                        cosmic::iced::Color::from_rgba(c[0], c[1], c[2], 1.0),
                                    ),
                                    cosmic_bg_config::Color::Gradient(
                                        cosmic_bg_config::Gradient { colors, radius },
                                    ) => {
                                        let stop_increment = 1.0 / (colors.len() - 1) as f32;
                                        let mut stop = 0.0;

                                        let mut linear = Linear::new(Degrees(radius));

                                        for &[r, g, b] in colors.iter() {
                                            linear = linear.add_stop(
                                                stop,
                                                cosmic::iced::Color::from_rgb(r, g, b),
                                            );
                                            stop += stop_increment;
                                        }

                                        Background::Gradient(cosmic::iced::core::Gradient::Linear(
                                            linear,
                                        ))
                                    }
                                }),
                                ..Default::default()
                            }
                        })))
                        .into()
                }
                None => image::Image::new(image::Handle::from_path(
                    "/usr/share/backgrounds/cosmic/orion_nebula_nasa_heic0601a.jpg",
                ))
                .content_fit(ContentFit::Cover)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            },
        };
        let active_icon = cosmic::theme::Svg::Custom(Rc::new(|t| svg::Style {
            color: Some(t.cosmic().accent_color().into()),
        }));
        Self {
            id: cosmic::widget::Id::unique(),
            choices: Vec::new(),
            output_logical_geo: Vec::new(),
            choice_labels: Vec::new(),
            bg_element,
            fg_element,
            menu_element: cosmic::widget::container(
                row![
                    row![
                        button::custom(
                            icon::Icon::from(
                                icon::from_name("screenshot-selection-symbolic").size(64)
                            )
                            .width(Length::Fixed(40.0))
                            .height(Length::Fixed(40.0))
                            .class(
                                if matches!(choice, Choice::Rectangle(..)) {
                                    active_icon.clone()
                                } else {
                                    cosmic::theme::Svg::default()
                                }
                            )
                        )
                        .selected(matches!(choice, Choice::Rectangle(..)))
                        .class(cosmic::theme::Button::Icon)
                        .on_press_maybe(can_capture_desktop.then(|| on_choice_change(
                            Choice::Rectangle(Rect::default(), DragState::None)
                        )))
                        .padding(space_xs),
                        button::custom(
                            icon::Icon::from(
                                icon::from_name("screenshot-window-symbolic").size(64)
                            )
                            .class(if matches!(choice, Choice::Window) {
                                active_icon.clone()
                            } else {
                                cosmic::theme::Svg::default()
                            })
                            .width(Length::Fixed(40.0))
                            .height(Length::Fixed(40.0))
                        )
                        .selected(matches!(choice, Choice::Window))
                        .class(cosmic::theme::Button::Icon)
                        .on_press(on_choice_change(Choice::Window))
                        .padding(space_xs),
                        button::custom(
                            icon::Icon::from(
                                icon::from_name("screenshot-screen-symbolic").size(64)
                            )
                            .width(Length::Fixed(40.0))
                            .height(Length::Fixed(40.0))
                            .class(
                                if matches!(choice, Choice::Output(..)) {
                                    active_icon.clone()
                                } else {
                                    cosmic::theme::Svg::default()
                                }
                            )
                        )
                        .selected(matches!(choice, Choice::Output(..)))
                        .class(cosmic::theme::Button::Icon)
                        .on_press_maybe(
                            can_capture_desktop
                                .then(|| on_choice_change(Choice::Output(output.name.clone())))
                        )
                        .padding(space_xs)
                    ]
                    .spacing(space_s)
                    .align_y(Alignment::Center),
                    divider::vertical::light().height(Length::Fixed(64.0)),
                    button::custom(text(fl!("capture"))).on_press_maybe(on_capture.filter(
                        |_| !matches!(choice, Choice::Rectangle(r, ..) if r.dimensions().is_none())
                    )),
                    divider::vertical::light().height(Length::Fixed(64.0)),
                    Element::from(dropdown(
                        save_locations.as_slice(),
                        Some(selected_save_location),
                        |i| i
                    ))
                    .map(dropdown_selected),
                    divider::vertical::light().height(Length::Fixed(64.0)),
                    button::custom(
                        icon::Icon::from(icon::from_name("window-close-symbolic").size(63))
                            .width(Length::Fixed(40.0))
                            .height(Length::Fixed(40.0))
                    )
                    .class(cosmic::theme::Button::Icon)
                    .on_press(on_cancel),
                ]
                .align_y(Alignment::Center)
                .spacing(space_s)
                .padding([space_xxs, space_s, space_xxs, space_s]),
            )
            .class(cosmic::theme::Container::Custom(Box::new(|theme| {
                let cosmic = theme.cosmic();
                cosmic::iced::widget::container::Style {
                    background: Some(Background::Color(
                        // TODO support blur effect in iced?
                        cosmic.background(false).component.base.into(),
                    )),
                    text_color: Some(cosmic.background(false).component.on.into()),
                    border: Border {
                        radius: cosmic.corner_radii.radius_s.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            })))
            .into(),
            choice,
            on_pointer_anchor: output.screenshot_anchor.is_none().then(|| {
                Box::new(move |point| on_pointer_anchor(window_id, point))
                    as Box<dyn Fn(Point) -> Msg>
            }),
        }
    }
}

impl<'a, Msg> cosmic::widget::Widget<Msg, cosmic::Theme, cosmic::Renderer>
    for ScreenshotSelection<'a, Msg>
{
    fn children(&self) -> Vec<cosmic::iced::core::widget::Tree> {
        vec![
            Tree::new(&self.bg_element),
            Tree::new(&self.fg_element),
            Tree::new(&self.menu_element),
        ]
    }

    fn diff(&mut self, tree: &mut cosmic::iced::core::widget::Tree) {
        tree.diff_children(&mut [
            &mut self.bg_element,
            &mut self.fg_element,
            &mut self.menu_element,
        ]);
    }

    fn overlay<'b>(
        &'b mut self,
        state: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &cosmic::iced::core::Rectangle,
        translation: iced::Vector,
    ) -> Option<overlay::Element<'b, Msg, cosmic::Theme, cosmic::Renderer>> {
        let children = [
            &mut self.bg_element,
            &mut self.fg_element,
            &mut self.menu_element,
        ]
        .into_iter()
        .zip(&mut state.children)
        .zip(layout.children())
        .filter_map(|((child, state), layout)| {
            child
                .as_widget_mut()
                .overlay(state, layout, renderer, viewport, translation)
        })
        .collect::<Vec<_>>();

        (!children.is_empty()).then(|| overlay::Group::with_children(children).overlay())
    }

    fn update(
        &mut self,
        tree: &mut cosmic::iced::core::widget::Tree,
        event: &cosmic::iced::core::Event,
        layout: Layout<'_>,
        cursor: cosmic::iced::core::mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn cosmic::iced::core::Clipboard,
        shell: &mut cosmic::iced::core::Shell<'_, Msg>,
        viewport: &cosmic::iced::core::Rectangle,
    ) {
        if let Some(on_anchor) = &self.on_pointer_anchor
            && matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. }))
            && let Some(position) = cursor.position()
        {
            shell.publish(on_anchor(position));
        }
        let children = [
            &mut self.bg_element,
            &mut self.fg_element,
            &mut self.menu_element,
        ];

        let layout = layout.children().collect::<Vec<_>>();
        // draw children in order
        for (i, (layout, child)) in layout.into_iter().zip(children).enumerate().rev() {
            let tree = &mut tree.children[i];

            child.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
            if shell.is_event_captured() {
                break;
            }
        }
    }

    fn mouse_interaction(
        &self,
        state: &Tree,
        layout: Layout<'_>,
        cursor: cosmic::iced::core::mouse::Cursor,
        viewport: &cosmic::iced::core::Rectangle,
        renderer: &cosmic::Renderer,
    ) -> cosmic::iced::core::mouse::Interaction {
        let children = [&self.bg_element, &self.fg_element, &self.menu_element];
        let layout = layout.children().collect::<Vec<_>>();
        for (i, (layout, child)) in layout.into_iter().zip(children).enumerate().rev() {
            let tree = &state.children[i];
            let interaction = child
                .as_widget()
                .mouse_interaction(tree, layout, cursor, viewport, renderer);
            if cursor.is_over(layout.bounds()) {
                return interaction;
            }
        }
        cosmic::iced::core::mouse::Interaction::default()
    }

    fn operate(
        &mut self,
        tree: &mut cosmic::iced::core::widget::Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn cosmic::widget::Operation<()>,
    ) {
        let layout = layout.children().collect::<Vec<_>>();
        let children = [
            &mut self.bg_element,
            &mut self.fg_element,
            &mut self.menu_element,
        ];
        for (i, (layout, child)) in layout.into_iter().zip(children).enumerate().rev() {
            let tree = &mut tree.children[i];
            child
                .as_widget_mut()
                .operate(tree, layout, renderer, operation);
        }
    }

    fn id(&self) -> Option<cosmic::widget::Id> {
        Some(self.id.clone())
    }

    fn set_id(&mut self, _id: cosmic::widget::Id) {
        self.id = _id;
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        tree: &mut cosmic::iced::core::widget::Tree,
        renderer: &cosmic::Renderer,
        limits: &cosmic::iced::core::layout::Limits,
    ) -> cosmic::iced::core::layout::Node {
        let children = &mut tree.children;
        let bg_image = &mut children[0];
        let bg_node = self
            .bg_element
            .as_widget_mut()
            .layout(bg_image, renderer, limits);
        let mut menu_node =
            self.menu_element
                .as_widget_mut()
                .layout(&mut children[2], renderer, limits);
        let menu_bounds = menu_node.bounds();
        let menu_top = (limits.max().height - menu_bounds.height - 32.0).max(0.0);
        menu_node = menu_node.move_to(Point {
            x: (limits.max().width - menu_bounds.width) / 2.0,
            y: menu_top,
        });
        let grid_limits = limits.max_height(menu_top);
        let fg_node = self.fg_element.as_widget_mut().layout(
            &mut children[1],
            renderer,
            if matches!(self.choice, Choice::Window) {
                &grid_limits
            } else {
                limits
            },
        );

        layout::Node::with_children(
            limits.resolve(Length::Fill, Length::Fill, Size::ZERO),
            vec![bg_node, fg_node, menu_node],
        )
    }

    fn draw(
        &self,
        tree: &cosmic::iced::core::widget::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &cosmic::iced::core::renderer::Style,
        layout: cosmic::iced::core::Layout<'_>,
        cursor: cosmic::iced::core::mouse::Cursor,
        viewport: &cosmic::iced::core::Rectangle,
    ) {
        use cosmic::iced::core::Renderer;
        let children = &[&self.bg_element, &self.fg_element, &self.menu_element];
        let mut children = layout.children().zip(children).enumerate();
        {
            let (i, (layout, child)) = children.next().unwrap();
            let bg_tree = &tree.children[i];
            child
                .as_widget()
                .draw(bg_tree, renderer, theme, style, layout, cursor, viewport);
        }

        // draw children in order
        for (i, (layout, child)) in children {
            renderer.with_layer(layout.bounds(), |renderer| {
                let tree = &tree.children[i];
                child
                    .as_widget()
                    .draw(tree, renderer, theme, style, layout, cursor, viewport);
            });
        }
    }

    fn drag_destinations(
        &self,
        state: &cosmic::iced::core::widget::Tree,
        layout: cosmic::iced::core::Layout<'_>,
        renderer: &cosmic::Renderer,
        dnd_rectangles: &mut cosmic::iced::core::clipboard::DndDestinationRectangles,
    ) {
        let children = &[&self.bg_element, &self.fg_element, &self.menu_element];
        for (i, (layout, child)) in layout.children().zip(children).enumerate() {
            let state = &state.children[i];
            child
                .as_widget()
                .drag_destinations(state, layout, renderer, dnd_rectangles);
        }
    }
}

impl<'a, Message> From<ScreenshotSelection<'a, Message>> for cosmic::Element<'a, Message>
where
    Message: 'static + Clone,
{
    fn from(w: ScreenshotSelection<'a, Message>) -> cosmic::Element<'a, Message> {
        Element::new(w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_grid_prefers_the_cell_at_the_pointer() {
        let area = Size::new(1200.0, 800.0);
        let grid = WindowGrid::new(6, area, 16.0);
        assert_eq!(grid.columns, 2);
        assert_eq!(
            grid.nearest_cell(Point::new(1100.0, 650.0), 6, area.width),
            5
        );
    }

    #[test]
    fn window_grid_skips_empty_cells_in_the_last_row() {
        let area = Size::new(1200.0, 800.0);
        let grid = WindowGrid::new(5, area, 16.0);
        assert_eq!(grid.columns, 2);
        assert_eq!(
            grid.nearest_cell(Point::new(1100.0, 790.0), 5, area.width),
            4
        );
    }
}
