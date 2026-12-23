//! A table tab: browse and edit its rows, or read how it is defined. Edits
//! are staged in the grid and written only when the user saves them.

use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{
    Editor, EditorState, Escape, Input, InputEvent, InputState, RopeExt as _,
};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::table::{Column, ColumnSort, DataTable, TableDelegate, TableState};
use gpui_kit::component::{h_flex, v_flex, Disableable as _, Sizable as _, Size, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::db::sql::{self, Direction};
use crate::db::{
    self, ObjectKind, Outcome, ResultSet, SessionManager, StatementResult, TableInfo, TableRef,
    Value,
};
use crate::ui::bridge::backend;
use crate::ui::i18n::{t, tf};
use crate::ui::icons::lucide;
use crate::ui::store::{store, Store};
use crate::ui::theme;
use crate::ui::views::common;
use crate::ui::views::result_grid::{self, GridState};
use crate::ui::views::selection::{self, CopyCells, PasteCells, Selectable, Selection};
use crate::ui::views::sql_completion::SqlCompletion;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowState {
    Saved,
    New,
    Deleted,
}

#[derive(Debug, Clone)]
struct Row {
    /// The values as loaded; empty for a new row.
    values: Vec<Value>,
    /// Staged values by column.
    edits: HashMap<usize, Value>,
    state: RowState,
}

impl Row {
    fn saved(values: Vec<Value>) -> Self {
        Self {
            values,
            edits: HashMap::new(),
            state: RowState::Saved,
        }
    }

    fn value(&self, column: usize) -> &Value {
        self.edits
            .get(&column)
            .or_else(|| self.values.get(column))
            .unwrap_or(&None)
    }

    fn is_dirty(&self) -> bool {
        self.state != RowState::Saved || !self.edits.is_empty()
    }
}

/// The statements that write the staged changes, one per changed row.
fn statements(table: &TableRef, columns: &[String], key: &[usize], rows: &[Row]) -> Vec<String> {
    let pairs = |row: &Row, indexes: &mut dyn Iterator<Item = usize>, staged: bool| {
        indexes
            .map(|index| {
                let value = if staged {
                    row.value(index)
                } else {
                    &row.values[index]
                };
                (columns[index].clone(), value.clone())
            })
            .collect::<Vec<_>>()
    };
    rows.iter()
        .filter(|row| row.is_dirty())
        .map(|row| {
            let mut changed: Vec<usize> = row.edits.keys().copied().collect();
            changed.sort_unstable();
            match row.state {
                RowState::New => sql::insert(table, &pairs(row, &mut changed.into_iter(), true)),
                RowState::Deleted => {
                    sql::delete(table, &pairs(row, &mut key.iter().copied(), false))
                }
                RowState::Saved => sql::update(
                    table,
                    &pairs(row, &mut key.iter().copied(), false),
                    &pairs(row, &mut changed.into_iter(), true),
                ),
            }
        })
        .collect()
}

/// The lines of a CSV file as new rows. The first line names the columns,
/// matched to the table's exactly or else ignoring case; columns the file
/// leaves out get their defaults on save.
fn imported_rows(columns: &[String], lines: &[Vec<Value>]) -> Result<Vec<Row>, SharedString> {
    let (header, records) = lines.split_first().ok_or_else(|| t("The file is empty."))?;
    let targets = header
        .iter()
        .map(|name| {
            let name = name.as_deref().unwrap_or_default();
            columns
                .iter()
                .position(|column| column == name)
                .or_else(|| {
                    columns
                        .iter()
                        .position(|column| column.eq_ignore_ascii_case(name))
                })
                .ok_or_else(|| tf("The table has no column {name}.", &[("name", name)]))
        })
        .collect::<Result<Vec<_>, _>>()?;
    records
        .iter()
        .enumerate()
        .map(|(index, record)| {
            if record.len() != targets.len() {
                return Err(tf(
                    "Line {line} has {count} fields; the header has {expected}.",
                    &[
                        ("line", &(index + 2).to_string()),
                        ("count", &record.len().to_string()),
                        ("expected", &targets.len().to_string()),
                    ],
                ));
            }
            Ok(Row {
                values: Vec::new(),
                edits: targets
                    .iter()
                    .copied()
                    .zip(record.iter().cloned())
                    .collect(),
                state: RowState::New,
            })
        })
        .collect()
}

/// `now` as a column of `type_name` takes it, or `None` when the column does
/// not hold a time. In UTC, like SQLite's `CURRENT_TIMESTAMP`; types with a
/// time zone get the offset, so they mean the same instant anywhere.
fn now_as(type_name: &str, now: chrono::DateTime<chrono::Utc>) -> Value {
    let name = type_name.to_lowercase();
    let base = name.split([' ', '(']).next().unwrap_or_default();
    let format = match base {
        "date" => "%Y-%m-%d",
        "time" | "timetz" => "%H:%M:%S",
        "datetime" | "timestamp" | "timestamptz" => "%Y-%m-%d %H:%M:%S",
        _ => return None,
    };
    let zoned = base.ends_with("tz") || name.contains("with time zone");
    Some(format!(
        "{}{}",
        now.format(format),
        if zoned { "+00" } else { "" }
    ))
}

/// The length of a nanoid unless its author chose another.
const NANOID_LENGTH: usize = 21;

/// Whether a column looks like it holds nanoids: all its values are as long as
/// one, or it has none yet and is declared that long, as in `varchar(21)`.
fn holds_nanoids<'a>(type_name: &str, values: impl Iterator<Item = &'a str>) -> bool {
    let mut values = values.peekable();
    if values.peek().is_none() {
        let name = type_name.to_lowercase();
        return name.contains("char") && name.ends_with(&format!("({NANOID_LENGTH})"));
    }
    values.all(|value| value.len() == NANOID_LENGTH)
}

fn nanoid() -> String {
    const ALPHABET: &[u8; 64] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz_-";
    let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    [first.as_bytes(), second.as_bytes()]
        .into_iter()
        // Byte 6 holds the UUID version; the low six bits of the others are random.
        .flat_map(|bytes| bytes[..6].iter().chain(&bytes[7..]))
        .take(NANOID_LENGTH)
        .map(|byte| char::from(ALPHABET[usize::from(byte & 63)]))
        .collect()
}

/// Why a save must be rolled back, if it must. Every staged statement has to
/// change exactly the one row it was written for.
fn save_failure(results: &[StatementResult], expected: usize) -> Option<String> {
    for (index, result) in results.iter().enumerate() {
        match &result.outcome {
            Outcome::Error { message, .. } => return Some(message.clone()),
            // The first result opens the transaction and the last ends it.
            Outcome::Affected(count) if (1..=expected).contains(&index) && *count != 1 => {
                return Some(format!(
                    "statement {index} changed {count} rows instead of 1"
                ))
            }
            _ => {}
        }
    }
    (results.len() != expected + 2).then(|| "the save did not finish".to_string())
}

struct Editing {
    row: usize,
    column: usize,
    input: Entity<InputState>,
    /// What the input showed at first; a cell left like that is not staged, so
    /// a NULL that was only clicked stays NULL.
    initial: SharedString,
}

pub struct EditGrid {
    columns: Vec<db::Column>,
    /// Indexes of the primary-key columns; empty makes the grid read-only.
    key: Vec<usize>,
    rows: Vec<Row>,
    more: bool,
    order: Option<(usize, Direction)>,
    editing: Option<Editing>,
    selection: Selection,
    view: WeakEntity<TableView>,
    /// Redis and Qdrant keep their own order.
    sortable: bool,
}

impl EditGrid {
    fn pending(&self) -> usize {
        self.rows.iter().filter(|row| row.is_dirty()).count()
    }

    fn editable(&self) -> bool {
        !self.key.is_empty()
    }

    /// Stages `value` for a cell, or drops the edit when it equals what was loaded.
    fn stage(&mut self, row: usize, column: usize, value: Value) {
        let Some(row) = self.rows.get_mut(row) else {
            return;
        };
        if row.state != RowState::New && row.values.get(column) == Some(&value) {
            row.edits.remove(&column);
        } else {
            row.edits.insert(column, value);
        }
    }

    /// Stages for each of `cells` what `value` gives for its column; rows
    /// staged for deletion keep theirs.
    fn set_cells(&mut self, cells: &[(usize, usize)], value: impl Fn(&db::Column) -> Value) {
        for &(row, column) in cells {
            if self
                .rows
                .get(row)
                .is_some_and(|row| row.state != RowState::Deleted)
            {
                let value = value(&self.columns[column]);
                self.stage(row, column, value);
            }
        }
    }

    /// Closes the cell being edited and stages what was typed in it.
    fn finish_edit(&mut self, cx: &App) {
        if let Some(editing) = self.editing.take() {
            let text = editing.input.read(cx).value();
            if text != editing.initial {
                self.stage(editing.row, editing.column, Some(text.to_string()));
            }
        }
    }

    /// Stages a saved row for deletion or takes that back; drops a new row.
    fn toggle_delete(&mut self, row: usize) {
        match self.rows.get(row).map(|row| row.state) {
            Some(RowState::New) => {
                self.rows.remove(row);
            }
            Some(RowState::Saved) => self.rows[row].state = RowState::Deleted,
            Some(RowState::Deleted) => self.rows[row].state = RowState::Saved,
            None => {}
        }
    }

    /// Stages `rows` for deletion, dropping new ones, or restores them.
    fn set_deleted(&mut self, rows: &[usize], delete: bool) {
        // From the bottom, so dropping a new row leaves the others in place.
        for &row in rows.iter().rev() {
            match self.rows.get(row).map(|row| row.state) {
                Some(RowState::New) if delete => {
                    self.rows.remove(row);
                }
                Some(RowState::Saved) if delete => self.rows[row].state = RowState::Deleted,
                Some(RowState::Deleted) if !delete => self.rows[row].state = RowState::Saved,
                _ => {}
            }
        }
    }

    /// Stages pasted `lines` over the picked cells; rows staged for deletion keep theirs.
    fn paste(&mut self, lines: &[Vec<Value>]) {
        let Some(picked) = self.selection.picked() else {
            return;
        };
        let targets = selection::spread(&picked, lines, self.rows.len(), self.columns.len());
        for (row, col, value) in targets {
            if self.rows[row].state != RowState::Deleted {
                self.stage(row, col - 1, value);
            }
        }
    }

    fn row_text(&self, row: usize) -> String {
        (0..self.columns.len())
            .map(|column| self.rows[row].value(column).as_deref().unwrap_or("NULL"))
            .collect::<Vec<_>>()
            .join("\t")
    }
}

impl Selectable for EditGrid {
    fn selection(&self) -> &Selection {
        &self.selection
    }

    fn selection_mut(&mut self) -> &mut Selection {
        &mut self.selection
    }

    fn value(&self, row: usize, col: usize) -> Value {
        self.rows[row].value(col - 1).clone()
    }

    fn clicked(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut App) {
        if col == 0 {
            return;
        }
        let view = self.view.clone();
        // See `perform_sort`.
        window.defer(cx, move |window, cx| {
            let _ = view.update(cx, |view, cx| view.edit(row, col - 1, window, cx));
        });
    }
}

impl TableDelegate for EditGrid {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len() + 1
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        if col_ix == 0 {
            return Column::new("#", "#")
                .width(px(56.))
                .fixed_left()
                .text_right()
                .p_0()
                .resizable(false)
                .movable(false)
                .selectable(false);
        }
        let index = col_ix - 1;
        let column = &self.columns[index];
        let longest = self
            .rows
            .iter()
            .take(50)
            .map(|row| {
                row.value(index)
                    .as_ref()
                    .map_or(4, |text| text.chars().count())
            })
            .chain([column.name.chars().count()])
            .max()
            .unwrap_or(0);
        let grid_column = Column::new(format!("column-{col_ix}"), column.name.clone())
            .width(px((longest as f32 * 8.5 + 24.).clamp(64., 320.)))
            .p_0()
            .movable(false);
        let grid_column = if self.sortable {
            grid_column.sortable()
        } else {
            grid_column
        };
        let grid_column = match self.order {
            Some((ordered, Direction::Ascending)) if ordered == index => grid_column.ascending(),
            Some((ordered, Direction::Descending)) if ordered == index => grid_column.descending(),
            _ => grid_column,
        };
        if column.numeric {
            grid_column.text_right()
        } else {
            grid_column
        }
    }

    /// Sorting asks the database again, so it is refused while edits are staged.
    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        if col_ix == 0 || self.pending() > 0 {
            return;
        }
        let order = match sort {
            ColumnSort::Ascending => Some((col_ix - 1, Direction::Ascending)),
            ColumnSort::Descending => Some((col_ix - 1, Direction::Descending)),
            ColumnSort::Default => None,
        };
        let view = self.view.clone();
        // The view reads this grid while it reloads, so let this update finish
        // first. `window.defer`, not `cx.defer_in`: that one runs inside an
        // update of this grid again.
        window.defer(cx, move |window, cx| {
            let _ = view.update(cx, |view, cx| {
                view.order = order;
                view.load(Load::Replace, window, cx);
            });
        });
    }

    fn has_more(&self, _: &App) -> bool {
        self.more
    }

    fn load_more(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        let view = self.view.clone();
        // See `perform_sort`.
        window.defer(cx, move |window, cx| {
            let _ = view.update(cx, |view, cx| view.load(Load::Append, window, cx));
        });
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let grid = cx.weak_entity();
        let copy = |text: String| {
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
            }
        };
        let picked = self
            .selection
            .picked()
            .filter(|picked| picked.has_row(row_ix));
        let copied = picked.as_ref().and_then(|_| selection::copied(self, cx));
        let menu = menu
            .when_some(copied, |menu, text| {
                menu.item(PopupMenuItem::new(t("Copy")).on_click(copy(text)))
            })
            .item(PopupMenuItem::new(t("Copy row")).on_click(copy(self.row_text(row_ix))));
        let menu = result_grid::view_json_item(menu, result_grid::picked_json(self, row_ix));
        if !self.editable() {
            return menu;
        }
        let rows = picked
            .as_ref()
            .map_or_else(|| vec![row_ix], |picked| picked.rows(self.rows.len()));
        let cells: Vec<(usize, usize)> = picked
            .map(|picked| {
                let cols = picked.cols(self.columns.len());
                rows.iter()
                    .flat_map(|&row| cols.clone().map(move |col| (row, col - 1)))
                    .collect()
            })
            .unwrap_or_default();
        let delete = self.rows[row_ix].state != RowState::Deleted;
        let now = chrono::Utc::now();
        let times = cells
            .iter()
            .all(|&(_, column)| now_as(&self.columns[column].type_name, now).is_some());
        // A time can be written in as many characters as a nanoid.
        let nanoids = !times
            && cells.iter().all(|&(_, column)| {
                let values = self.rows.iter().filter_map(|row| row.values.get(column));
                holds_nanoids(
                    &self.columns[column].type_name,
                    values.filter_map(|value| value.as_deref()),
                )
            });
        let change = |grid: WeakEntity<TableState<Self>>, apply: Box<dyn Fn(&mut Self)>| {
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                let _ = grid.update(cx, |grid, cx| {
                    apply(grid.delegate_mut());
                    cx.notify();
                });
            }
        };
        let label = match (delete, rows.len() > 1) {
            (true, false) => t("Delete row"),
            (true, true) => t("Delete rows"),
            (false, false) => t("Restore row"),
            (false, true) => t("Restore rows"),
        };
        menu.separator()
            .when(!cells.is_empty() && delete, |menu| {
                let time_cells = times.then(|| cells.clone());
                let nanoid_cells = nanoids.then(|| cells.clone());
                menu.when_some(time_cells, |menu, cells| {
                    menu.item(PopupMenuItem::new(t("Set to now")).on_click(change(
                        grid.clone(),
                        Box::new(move |this| {
                            let now = chrono::Utc::now();
                            this.set_cells(&cells, |column| now_as(&column.type_name, now));
                        }),
                    )))
                })
                .when_some(nanoid_cells, |menu, cells| {
                    menu.item(PopupMenuItem::new(t("Generate nanoid")).on_click(change(
                        grid.clone(),
                        Box::new(move |this| this.set_cells(&cells, |_| Some(nanoid()))),
                    )))
                })
                .item(PopupMenuItem::new(t("Set NULL")).on_click(change(
                    grid.clone(),
                    Box::new(move |this| this.set_cells(&cells, |_| None)),
                )))
            })
            .item(PopupMenuItem::new(label).on_click(change(
                grid,
                Box::new(move |this| this.set_deleted(&rows, delete)),
            )))
    }

    /// The cells draw their own padding, so the header does too.
    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .px_2()
            .child(self.column(col_ix, cx).name.clone())
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let picked = self.selection.contains(row_ix, col_ix);
        let row = &self.rows[row_ix];
        if col_ix == 0 {
            let number = div()
                .text_color(match row.state {
                    RowState::Saved => theme::STENCIL_FAINT,
                    RowState::New => theme::AMBER_TEXT,
                    RowState::Deleted => theme::RED_TEXT,
                })
                .child((row_ix + 1).to_string());
            return selection::cell_area(number, row_ix, col_ix, picked, cx).into_any_element();
        }
        let column = col_ix - 1;
        if let Some(editing) = &self.editing {
            if editing.row == row_ix && editing.column == column {
                let view = self.view.clone();
                let input = Input::new(&editing.input)
                    .small()
                    .appearance(false)
                    // Several cells go into the grid, not into this one cell.
                    .on_paste(move |item, window, cx| {
                        let block = item
                            .text()
                            .is_some_and(|text| text.trim_end().contains(['\t', '\n']));
                        if block {
                            let view = view.clone();
                            window.defer(cx, move |_, cx| {
                                let _ = view.update(cx, |view, cx| view.paste(cx));
                            });
                        }
                        block
                    });
                let cell = div()
                    .size_full()
                    .flex()
                    .items_center()
                    .px_1()
                    // The grid's menu acts on the cell, so what was typed is
                    // staged before the menu opens.
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|table, _: &MouseDownEvent, window, cx| {
                            table.delegate_mut().finish_edit(cx);
                            table.focus_handle(cx).focus(window, cx);
                            cx.notify();
                        }),
                    )
                    // Drops what was typed; the cell stays picked for the keyboard.
                    .on_action(cx.listener(|table, _: &Escape, window, cx| {
                        table.delegate_mut().editing = None;
                        table.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }))
                    .child(input);
                return selection::grid_menu(cell, row_ix, cx).into_any_element();
            }
        }
        let cell = result_grid::cell(row.value(column)).w_full();
        let cell = match row.state {
            RowState::Deleted => cell.text_color(theme::STENCIL_FAINT).line_through(),
            _ if row.edits.contains_key(&column) => cell
                .px_1()
                .border_1()
                .border_color(theme::AMBER)
                .text_color(theme::AMBER_TEXT),
            _ => cell,
        };
        selection::cell_area(cell, row_ix, col_ix, picked, cx).into_any_element()
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        if col_ix == 0 {
            return (row_ix + 1).to_string();
        }
        self.rows[row_ix]
            .value(col_ix - 1)
            .clone()
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Data,
    Structure,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Load {
    Replace,
    Append,
}

/// One part of a table's definition: a grid of facts, or its DDL text.
enum Section {
    Grid(SharedString, Entity<GridState>),
    Text(SharedString, SharedString),
}

pub struct TableView {
    store: Entity<Store>,
    connection: String,
    /// The connection's driver; Redis and Qdrant tables are read-only here.
    driver: String,
    info: TableInfo,
    mode: Mode,
    filter: Entity<EditorState>,
    grid: Option<Entity<TableState<EditGrid>>>,
    order: Option<(usize, Direction)>,
    loading: bool,
    saving: bool,
    /// Whether the whole table is being read for a CSV export.
    exporting: bool,
    /// Whether the connection was read-only when the grid was built.
    read_only: bool,
    /// When the rows shown were loaded, as `14:02:31`; proof that a reload ran
    /// when the rows came back the same.
    loaded_at: Option<SharedString>,
    structure_loading: bool,
    /// Set for a moment at each reload, so the rows stay hidden long enough
    /// to be seen even when the database answers at once.
    reloading: bool,
    /// Whether a reload from the first row is running.
    replacing: bool,
    error: Option<SharedString>,
    structure: Vec<Section>,
    section: usize,
    _subscriptions: Vec<Subscription>,
    _edit: Option<Subscription>,
}

/// How long the rows stay hidden at a reload, at least.
const RELOAD_BLINK: Duration = Duration::from_millis(200);

impl TableView {
    /// Whether the connection is marked read-only; its rows cannot be edited.
    fn read_only(&self, cx: &App) -> bool {
        self.store
            .read(cx)
            .connection(&self.connection)
            .is_some_and(|record| record.read_only)
    }

    pub fn new(
        connection: String,
        info: TableInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = store(cx);
        let driver = store
            .read(cx)
            .connection(&connection)
            .map(|record| record.driver.clone())
            .unwrap_or_default();
        let (language, placeholder) = match driver.as_str() {
            db::DRIVER_REDIS => ("plaintext", t("key pattern, e.g. user:*")),
            db::DRIVER_QDRANT => (
                "json",
                t(r#"filter, e.g. {"must": [{"key": "city", "match": {"value": "Oslo"}}]}"#),
            ),
            _ => ("sql", t("condition, e.g. id > 100")),
        };
        let filter = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(language)
                .line_number(false)
                .folding(false)
                .submit_on_enter(true)
                .placeholder(placeholder)
        });
        if db::is_sql(&driver) {
            // The condition is about this table alone, so only its columns are offered.
            let completion = Rc::new(SqlCompletion::default());
            *completion.tables.borrow_mut() = vec![info.clone()];
            filter.update(cx, |filter, _| {
                filter.lsp_mut().completion_provider = Some(completion);
            });
        }
        let _subscriptions = vec![
            cx.subscribe_in(
                &filter,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    // Shift+Enter starts a new line of the condition instead.
                    InputEvent::PressEnter { shift: false, .. } => this.reload(window, cx),
                    // The box grows with the condition's lines.
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            ),
            // The grid decides what can be edited when it is built; build it
            // again when the connection is switched to or from read-only.
            cx.observe_in(&store, window, |this, _, window, cx| {
                if this.read_only(cx) != this.read_only {
                    this.load(Load::Replace, window, cx);
                }
            }),
        ];
        let mut view = Self {
            store,
            connection,
            driver,
            info,
            mode: Mode::Data,
            filter,
            grid: None,
            order: None,
            loading: false,
            saving: false,
            exporting: false,
            read_only: false,
            loaded_at: None,
            structure_loading: false,
            reloading: false,
            replacing: false,
            error: None,
            structure: Vec::new(),
            section: 0,
            _subscriptions,
            _edit: None,
        };
        view.load(Load::Replace, window, cx);
        view
    }

    pub fn table(&self) -> &TableRef {
        &self.info.table
    }

    /// How many rows have staged changes.
    pub fn pending(&self, cx: &App) -> usize {
        self.grid
            .as_ref()
            .map_or(0, |grid| grid.read(cx).delegate().pending())
    }

    pub fn is_busy(&self) -> bool {
        self.loading || self.saving
    }

    /// `200 rows`, for the status line.
    pub fn summary(&self, cx: &App) -> Option<SharedString> {
        let grid = self.grid.as_ref()?.read(cx).delegate();
        let count = grid.rows.len().to_string();
        Some(if grid.more {
            tf("{count} rows, more available", &[("count", &count)])
        } else {
            tf("{count} rows", &[("count", &count)])
        })
    }

    /// Reads a page of the table on this tab's connection.
    fn fetch(
        &self,
        order: Option<(String, Direction)>,
        offset: usize,
        cx: &App,
    ) -> impl Future<Output = Result<ResultSet, String>> {
        let record = self.store.read(cx).connection(&self.connection).cloned();
        let app = self.store.read(cx).app();
        let table = self.info.table.clone();
        let filter = self.filter.read(cx).value().to_string();
        backend(async move {
            let record = record.ok_or("the connection was deleted")?;
            let session = app.state::<SessionManager>().connect(&record).await?;
            let order = order
                .as_ref()
                .map(|(name, direction)| (name.as_str(), *direction));
            session
                .page(&table, &filter, order, db::PAGE_SIZE, offset)
                .await
        })
    }

    /// Reloads what the tab shows: the structure, or the rows from the first
    /// one, asking first when edits would be lost.
    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Mode::Structure {
            self.blink(cx);
            self.load_structure(window, cx);
            return;
        }
        if self.pending(cx) == 0 {
            self.load(Load::Replace, window, cx);
            return;
        }
        let view = cx.weak_entity();
        common::confirm_delete(
            t("Discard changes?"),
            t("Reloading drops the changes that have not been saved."),
            None,
            t("Discard"),
            window,
            cx,
            move |window, cx| {
                let _ = view.update(cx, |view, cx| view.load(Load::Replace, window, cx));
            },
        );
    }

    /// Hides what the tab shows for a moment; data and structure reload alike.
    fn blink(&mut self, cx: &mut Context<Self>) {
        self.reloading = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RELOAD_BLINK).await;
            let _ = this.update(cx, |this, cx| {
                this.reloading = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load(&mut self, load: Load, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let offset = match (&self.grid, load) {
            (Some(grid), Load::Append) => grid
                .read(cx)
                .delegate()
                .rows
                .iter()
                .filter(|row| row.state != RowState::New)
                .count(),
            _ => 0,
        };
        let order = self.order.and_then(|(index, direction)| {
            Some((self.info.columns.get(index)?.name.clone(), direction))
        });
        let ran = self.fetch(order, offset, cx);
        self.loading = true;
        self.error = None;
        if load == Load::Replace {
            self.replacing = true;
            self.blink(cx);
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let ran = ran.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.loading = false;
                this.replacing = false;
                match ran {
                    Ok(page) => this.show(page, load, window, cx),
                    Err(error) => this.error = Some(error.into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show(
        &mut self,
        mut page: ResultSet,
        load: Load,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let more = page.rows.len() == db::PAGE_SIZE;
        let rows = page.rows.into_iter().map(Row::saved);
        self.loaded_at = Some(chrono::Local::now().format("%H:%M:%S").to_string().into());
        if let (Some(grid), Load::Append) = (&self.grid, load) {
            grid.update(cx, |grid, cx| {
                let delegate = grid.delegate_mut();
                delegate.rows.extend(rows);
                delegate.more = more;
                cx.notify();
            });
            return;
        }
        // PostgreSQL's rows come without types; the table's definition has them.
        for column in &mut page.columns {
            if let Some(info) = self.info.columns.iter().find(|c| c.name == column.name) {
                column.type_name = info.type_name.clone();
            }
        }
        // Views and tables without a primary key cannot be edited: there is
        // no way to say which row a change belongs to.
        self.read_only = self.read_only(cx);
        let key = if self.info.kind == ObjectKind::Table && !self.read_only {
            page.columns
                .iter()
                .enumerate()
                .filter(|(_, column)| {
                    self.info
                        .columns
                        .iter()
                        .any(|info| info.primary_key && info.name == column.name)
                })
                .map(|(index, _)| index)
                .collect()
        } else {
            Vec::new()
        };
        let delegate = EditGrid {
            columns: page.columns,
            key,
            rows: rows.collect(),
            more,
            order: self.order,
            editing: None,
            selection: Selection::default(),
            view: cx.weak_entity(),
            sortable: db::is_sql(&self.driver),
        };
        let grid = cx.new(|cx| {
            TableState::new(delegate, window, cx)
                .cell_selectable(true)
                .row_selectable(false)
                .row_header(false)
                .col_movable(false)
        });
        self._subscriptions.truncate(1);
        self._subscriptions
            .push(cx.observe(&grid, |_, _, cx| cx.notify()));
        selection::track(&grid, cx);
        self.grid = Some(grid);
    }

    /// Puts an input in the cell.
    fn edit(&mut self, row: usize, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(grid) = self.grid.clone() else {
            return;
        };
        let current = {
            let delegate = grid.read(cx).delegate();
            match delegate.rows.get(row) {
                Some(found) if delegate.editable() && found.state != RowState::Deleted => {
                    found.value(column).clone().unwrap_or_default()
                }
                _ => return,
            }
        };
        self.commit(cx);
        // Without its own menu: a right-click opens the grid's, as on any cell.
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(current)
                .context_menu(false)
        });
        self._edit = Some(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.commit(cx);
                    // The input is gone; the arrow keys go on from its cell.
                    if let Some(grid) = &this.grid {
                        grid.focus_handle(cx).focus(window, cx);
                    }
                }
                InputEvent::Blur => this.commit(cx),
                _ => {}
            },
        ));
        // All selected: typing replaces the value and Cmd+C copies it.
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let initial = input.read(cx).value();
        grid.update(cx, |grid, cx| {
            grid.delegate_mut().editing = Some(Editing {
                row,
                column,
                input,
                initial,
            });
            cx.notify();
        });
    }

    /// Stages what was typed in the cell being edited.
    fn commit(&mut self, cx: &mut Context<Self>) {
        let Some(grid) = self.grid.clone() else {
            return;
        };
        grid.update(cx, |grid, cx| {
            if grid.delegate().editing.is_some() {
                grid.delegate_mut().finish_edit(cx);
                cx.notify();
            }
        });
    }

    /// Stages the clipboard over the picked cells.
    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let Some(grid) = self.grid.clone() else {
            return;
        };
        self.commit(cx);
        let lines = selection::parse(&text);
        grid.update(cx, |grid, cx| {
            if grid.delegate().editable() {
                grid.delegate_mut().paste(&lines);
                cx.notify();
            }
        });
    }

    /// Stages `value` for a cell, as typing it into the cell would.
    pub fn stage(&mut self, row: usize, column: usize, value: Value, cx: &mut Context<Self>) {
        if let Some(grid) = &self.grid {
            grid.update(cx, |grid, cx| {
                grid.delegate_mut().stage(row, column, value);
                cx.notify();
            });
        }
    }

    /// Stages a row for deletion, or takes that back.
    pub fn toggle_delete(&mut self, row: usize, cx: &mut Context<Self>) {
        if let Some(grid) = &self.grid {
            grid.update(cx, |grid, cx| {
                grid.delegate_mut().toggle_delete(row);
                cx.notify();
            });
        }
    }

    pub fn add_row(&mut self, cx: &mut Context<Self>) {
        let Some(grid) = self.grid.clone() else {
            return;
        };
        grid.update(cx, |grid, cx| {
            let rows = &mut grid.delegate_mut().rows;
            rows.push(Row {
                values: Vec::new(),
                edits: HashMap::new(),
                state: RowState::New,
            });
            let last = rows.len() - 1;
            grid.scroll_to_row(last, cx);
        });
    }

    /// Stages the rows of a CSV file the user picks as new rows, to be
    /// reviewed and saved like any other.
    // ponytail: the whole file is read and staged in memory, one INSERT per
    // row on save; stream it through COPY if files of millions of rows matter.
    fn import_csv(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Import")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let read = backend(async move {
                tokio::fs::read_to_string(&path)
                    .await
                    .map_err(|error| format!("cannot read {}: {error}", path.display()))
            })
            .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let staged = read
                    .map_err(SharedString::from)
                    .and_then(|text| this.stage_csv(&text, cx));
                let notification = match staged {
                    Ok(count) => Notification::success(tf(
                        "Staged {count} new rows. Review and save them.",
                        &[("count", &count.to_string())],
                    )),
                    Err(error) => Notification::error(error),
                };
                window.push_notification(notification, cx);
            });
        })
        .detach();
    }

    /// Stages the rows of `text` as new rows; how many, or why none were.
    fn stage_csv(&mut self, text: &str, cx: &mut Context<Self>) -> Result<usize, SharedString> {
        let grid = self
            .grid
            .clone()
            .ok_or_else(|| t("The rows are not loaded yet."))?;
        grid.update(cx, |grid, cx| {
            let delegate = grid.delegate_mut();
            let columns: Vec<String> = delegate.columns.iter().map(|c| c.name.clone()).collect();
            let rows = imported_rows(&columns, &selection::parse_csv(text))?;
            let (first, count) = (delegate.rows.len(), rows.len());
            delegate.rows.extend(rows);
            if count > 0 {
                grid.scroll_to_row(first, cx);
            }
            cx.notify();
            Ok(count)
        })
    }

    /// Saves every row of the table that the WHERE filter keeps, in the order
    /// shown, as a CSV file the user names. Staged changes are not in it: it
    /// is what the database holds.
    // ponytail: the whole table is held in memory before it is written;
    // stream pages to the file if tables far beyond memory need exporting.
    fn export_csv(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.exporting {
            return;
        }
        let Some(record) = self.store.read(cx).connection(&self.connection).cloned() else {
            return;
        };
        let app = self.store.read(cx).app();
        let table = self.info.table.clone();
        let filter = self.filter.read(cx).value().to_string();
        // Pages need a fixed order to neither skip nor repeat rows: the one
        // shown, else the primary key.
        let order = self
            .order
            .and_then(|(index, direction)| Some((self.info.columns.get(index)?, direction)))
            .or_else(|| {
                let key = self.info.columns.iter().find(|column| column.primary_key)?;
                Some((key, Direction::Ascending))
            })
            .map(|(column, direction)| (column.name.clone(), direction));
        let folder = dirs::download_dir().unwrap_or_default();
        let picked = cx.prompt_for_new_path(&folder, Some(&format!("{}.csv", table.name)));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = picked.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.exporting = true;
                cx.notify();
            });
            let written = backend(async move {
                let session = app.state::<SessionManager>().connect(&record).await?;
                let order = order
                    .as_ref()
                    .map(|(name, direction)| (name.as_str(), *direction));
                let all = session.read_all(&table, &filter, order).await?;
                tokio::fs::write(&path, result_grid::to_csv(&all))
                    .await
                    .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
                Ok::<_, String>(all.rows.len())
            })
            .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.exporting = false;
                let notification = match written {
                    Ok(rows) => Notification::success(tf(
                        "Saved {rows} rows.",
                        &[("rows", &rows.to_string())],
                    )),
                    Err(error) => Notification::error(error),
                };
                window.push_notification(notification, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn statements(&self, cx: &App) -> Vec<String> {
        let Some(grid) = &self.grid else {
            return Vec::new();
        };
        let delegate = grid.read(cx).delegate();
        let columns: Vec<String> = delegate
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect();
        statements(&self.info.table, &columns, &delegate.key, &delegate.rows)
    }

    fn review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        let text: SharedString = self.statements(cx).join(";\n\n").into();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title(t("Pending changes")).w(px(720.)).child(
                div()
                    .id("review-sql")
                    .max_h(px(420.))
                    .overflow_y_scroll()
                    .p_3()
                    .rounded(theme::RADIUS)
                    .bg(theme::INK)
                    .text_sm()
                    .text_color(theme::STENCIL_DIM)
                    .child(text.clone()),
            )
        });
    }

    /// Writes every staged change in one transaction, or none of them. Inside
    /// a transaction the user opened, a savepoint stands in for it, so a
    /// failed save leaves their transaction as it was.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        let statements = self.statements(cx);
        if statements.is_empty() || self.saving {
            return;
        }
        let expected = statements.len();
        let record = self.store.read(cx).connection(&self.connection).cloned();
        let app = self.store.read(cx).app();
        let saved = backend(async move {
            let record = record.ok_or("the connection was deleted")?;
            let session = app.state::<SessionManager>().connect(&record).await?;
            let (open, close, undo) = if session.in_transaction().await {
                (
                    "SAVEPOINT noverdbee_save",
                    "RELEASE SAVEPOINT noverdbee_save",
                    "ROLLBACK TO SAVEPOINT noverdbee_save; RELEASE SAVEPOINT noverdbee_save",
                )
            } else {
                ("BEGIN", "COMMIT", "ROLLBACK")
            };
            let sql = format!("{open};\n{};\n{close};", statements.join(";\n"));
            let failure = save_failure(&session.run(sql).await, expected);
            if failure.is_some() {
                session.run(undo.to_string()).await;
            }
            Ok::<_, String>(failure)
        });
        self.saving = true;
        self.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let failure = saved.await.unwrap_or_else(Some);
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match failure {
                    Some(error) => this.error = Some(error.into()),
                    None => this.load(Load::Replace, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn show_structure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = Mode::Structure;
        cx.notify();
        if self.structure.is_empty() {
            self.load_structure(window, cx);
        }
    }

    /// Reads the table's structure again and replaces what is shown.
    fn load_structure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.structure_loading {
            return;
        }
        let Some(record) = self.store.read(cx).connection(&self.connection).cloned() else {
            return;
        };
        let app = self.store.read(cx).app();
        let table = self.info.table.clone();
        self.structure_loading = true;
        cx.spawn_in(window, async move |this, cx| {
            let loaded = backend(async move {
                let session = app.state::<SessionManager>().connect(&record).await?;
                let queries = session.structure_queries(&table);
                let sql: Vec<String> = queries.iter().map(|(_, sql)| sql.clone()).collect();
                let results = session.run(sql.join(";\n")).await;
                Ok::<_, String>((queries, results))
            })
            .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.structure_loading = false;
                this.structure.clear();
                match loaded {
                    Ok((queries, results)) => {
                        for ((title, _), result) in queries.into_iter().zip(results) {
                            let title = t(title);
                            match result.outcome {
                                Outcome::Rows(rows) if title == t("Definition") => {
                                    let text = rows
                                        .rows
                                        .into_iter()
                                        .flatten()
                                        .flatten()
                                        .collect::<Vec<_>>()
                                        .join("\n\n");
                                    this.structure.push(Section::Text(title, text.into()));
                                }
                                Outcome::Rows(rows) => this.structure.push(Section::Grid(
                                    title,
                                    result_grid::new_grid(rows, window, cx),
                                )),
                                Outcome::Error { message, .. } => {
                                    this.structure.push(Section::Text(title, message.into()))
                                }
                                Outcome::Affected(_) => {}
                            }
                        }
                    }
                    Err(error) => this.error = Some(error.into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let mode = |id: &'static str, label: SharedString, mode: Mode| {
            let button = Button::new(id).small().label(label);
            if self.mode == mode {
                button.primary()
            } else {
                button.ghost()
            }
        };
        let editable = self
            .grid
            .as_ref()
            .is_some_and(|grid| grid.read(cx).delegate().editable());
        // One row fits the toolbar; each further line of the condition adds a
        // row, up to five, past which the box scrolls.
        let filter = self.filter.read(cx);
        let rows = filter.text().lines_len().min(5) as f32;
        let filter_height = px(24.) + filter.line_height().unwrap_or(px(20.)) * (rows - 1.);
        h_flex()
            .min_h_8()
            .py_1()
            .flex_shrink_0()
            .gap_2()
            .px_2()
            .border_b_1()
            .border_color(theme::RIB)
            .bg(theme::RAIL)
            .child(
                mode("mode-data", t("Data"), Mode::Data).on_click(cx.listener(|this, _, _, cx| {
                    this.mode = Mode::Data;
                    cx.notify();
                })),
            )
            .child(
                mode("mode-structure", t("Structure"), Mode::Structure)
                    .on_click(cx.listener(|this, _, window, cx| this.show_structure(window, cx))),
            )
            .map(|toolbar| match self.mode {
                Mode::Data => toolbar
                    .child(
                        div()
                            .pl_2()
                            .text_size(px(11.))
                            .text_color(theme::STENCIL_MUTE)
                            .child(match self.driver.as_str() {
                                db::DRIVER_REDIS => "MATCH",
                                db::DRIVER_QDRANT => "FILTER",
                                _ => "WHERE",
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Editor::new(&self.filter).xsmall().h(filter_height)),
                    ),
                // Keeps Refresh at the right edge in both modes.
                Mode::Structure => toolbar.child(div().flex_1()),
            })
            .child(
                Button::new("refresh")
                    .ghost()
                    .small()
                    .icon(lucide("refresh-cw"))
                    .tooltip(t("Refresh (Cmd+R)"))
                    // The spinner is the sign that a reload is running.
                    .loading(self.loading || self.structure_loading)
                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
            )
            .when(self.mode == Mode::Data, |toolbar| {
                toolbar.child(
                    Button::new("export-table-csv")
                        .ghost()
                        .small()
                        .icon(lucide("file-down"))
                        .label(t("Export CSV"))
                        .tooltip(t("Save every row the filter keeps, in the order shown"))
                        .loading(self.exporting)
                        .on_click(cx.listener(|this, _, window, cx| this.export_csv(window, cx))),
                )
            })
            .when(self.mode == Mode::Data && editable, |toolbar| {
                toolbar
                    .child(
                        Button::new("add-row")
                            .ghost()
                            .small()
                            .icon(lucide("plus"))
                            .label(t("Row"))
                            .on_click(cx.listener(|this, _, _, cx| this.add_row(cx))),
                    )
                    .child(
                        Button::new("import-csv")
                            .ghost()
                            .small()
                            .icon(lucide("file-up"))
                            .label(t("Import CSV"))
                            .tooltip(t(
                                "Stage the rows of a CSV file; its first line names the columns",
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.import_csv(window, cx)),
                            ),
                    )
            })
    }

    fn render_footer(&self, cx: &Context<Self>) -> impl IntoElement {
        let pending = self.pending(cx);
        let editable = self
            .grid
            .as_ref()
            .is_none_or(|grid| grid.read(cx).delegate().editable());
        let left = if pending > 0 {
            h_flex()
                .gap_2()
                .child(div().text_color(theme::AMBER_TEXT).child(tf(
                    "{count} pending changes",
                    &[("count", &pending.to_string())],
                )))
                .child(
                    Button::new("review")
                        .ghost()
                        .xsmall()
                        .label(t("Review SQL"))
                        .on_click(cx.listener(|this, _, window, cx| this.review(window, cx))),
                )
                .child(
                    Button::new("discard")
                        .ghost()
                        .xsmall()
                        .label(t("Discard"))
                        .disabled(self.saving)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.load(Load::Replace, window, cx)),
                        ),
                )
                .child(
                    Button::new("save")
                        .warning()
                        .xsmall()
                        .label(t("Save"))
                        .loading(self.saving)
                        .disabled(self.saving)
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                )
        } else if !editable {
            h_flex().child(if self.read_only(cx) {
                t("Read-only connection")
            } else if !db::is_sql(&self.driver) {
                t("Read-only: change data in the editor")
            } else if self.info.kind == ObjectKind::View {
                t("Read-only: this is a view")
            } else {
                t("Read-only: no primary key")
            })
        } else {
            h_flex()
        };
        h_flex()
            .h_7()
            .flex_shrink_0()
            .justify_between()
            .px_3()
            .bg(theme::RAIL)
            .border_t_1()
            .border_color(theme::RIB)
            .text_size(px(11.))
            .text_color(theme::STENCIL_MUTE)
            .child(left)
            .child(
                h_flex()
                    .gap_3()
                    .children(
                        self.loaded_at
                            .clone()
                            .map(|at| div().text_color(theme::STENCIL_FAINT).child(at)),
                    )
                    .children(self.summary(cx)),
            )
    }

    /// The line in place of rows that are on their way.
    fn render_loading(&self) -> AnyElement {
        common::loading(t("Loading...")).into_any_element()
    }

    fn render_placeholder(&self, text: SharedString) -> AnyElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(theme::STENCIL_FAINT)
            .child(text)
            .into_any_element()
    }

    fn render_data(&self, cx: &Context<Self>) -> impl IntoElement {
        // The rows on screen are stale while a reload runs, so they go away
        // until the new ones are in; the gap is what shows the reload ran.
        let grid = self
            .grid
            .as_ref()
            .filter(|_| !(self.reloading || self.replacing));
        let body = match grid {
            Some(grid) => div()
                .size_full()
                .text_sm()
                .on_action({
                    let grid = grid.clone();
                    move |_: &CopyCells, _, cx| {
                        if let Some(text) = selection::copied(grid.read(cx).delegate(), cx) {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        }
                    }
                })
                .on_action(cx.listener(|this, _: &PasteCells, _, cx| this.paste(cx)))
                .child(
                    DataTable::new(grid)
                        .with_size(Size::Size(px(32.)))
                        .bordered(false)
                        .header_row_height(px(32.)),
                )
                .into_any_element(),
            None if self.loading || self.reloading => self.render_loading(),
            None => self.render_placeholder(t("No rows")),
        };
        v_flex()
            .size_full()
            .children(
                self.error
                    .clone()
                    .map(|error| div().p_2().child(common::error_banner(error))),
            )
            .child(div().flex_1().min_h_0().child(body))
            .child(self.render_footer(cx))
    }

    fn render_structure(&self, cx: &Context<Self>) -> impl IntoElement {
        let tabs = h_flex()
            .h_6()
            .flex_shrink_0()
            .bg(theme::RAIL)
            .border_b_1()
            .border_color(theme::RIB)
            .children(self.structure.iter().enumerate().map(|(index, section)| {
                let title = match section {
                    Section::Grid(title, _) | Section::Text(title, _) => title.clone(),
                };
                let active = index == self.section;
                div()
                    .id(("section", index))
                    .h_full()
                    .flex()
                    .items_center()
                    .px_3()
                    .border_b_1()
                    .text_size(px(11.))
                    .cursor_pointer()
                    .border_color(if active {
                        Hsla::from(theme::STENCIL)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_color(if active {
                        theme::STENCIL
                    } else {
                        theme::STENCIL_MUTE
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.section = index;
                        cx.notify();
                    }))
                    .child(SharedString::from(title.to_uppercase()))
            }));
        let body = match self.structure.get(self.section) {
            Some(Section::Grid(_, grid)) => result_grid::grid(grid).into_any_element(),
            Some(Section::Text(_, text)) => div()
                .id("definition")
                .size_full()
                .overflow_y_scroll()
                .p_4()
                .bg(theme::INK)
                .text_sm()
                .text_color(theme::STENCIL_DIM)
                .child(text.clone())
                .into_any_element(),
            None => div().into_any_element(),
        };
        let body = if self.reloading || self.structure_loading {
            self.render_loading()
        } else {
            body
        };
        v_flex()
            .size_full()
            .child(tabs)
            .child(div().flex_1().min_h_0().child(body))
    }
}

impl Render for TableView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .bg(theme::PORT)
            .child(self.render_toolbar(cx))
            .child(div().flex_1().min_h_0().child(match self.mode {
                Mode::Data => self.render_data(cx).into_any_element(),
                Mode::Structure => self.render_structure(cx).into_any_element(),
            }))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: that would pull in GPUI's own `test` attribute.
    use super::{
        holds_nanoids, imported_rows, nanoid, now_as, save_failure, statements, Row, RowState,
    };
    use crate::db::{Outcome, StatementResult, TableRef};
    use std::collections::HashMap;
    use std::time::Duration;

    fn value(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    fn row(values: &[&str], edits: &[(usize, Option<&str>)], state: RowState) -> Row {
        Row {
            values: values.iter().map(|text| value(text)).collect(),
            edits: edits
                .iter()
                .map(|(column, text)| (*column, text.map(str::to_string)))
                .collect::<HashMap<_, _>>(),
            state,
        }
    }

    #[test]
    fn staged_changes_become_one_statement_per_row_keyed_on_the_original_key() {
        let table = TableRef {
            schema: None,
            name: "users".to_string(),
        };
        let columns = ["id".to_string(), "name".to_string(), "note".to_string()];
        let rows = [
            row(&["1", "ann", "x"], &[], RowState::Saved),
            // Changing the key itself still finds the row by its old key.
            row(
                &["2", "bo", "y"],
                &[(0, Some("20")), (2, None)],
                RowState::Saved,
            ),
            row(
                &["3", "cy", "z"],
                &[(1, Some("ignored"))],
                RowState::Deleted,
            ),
            row(&[], &[(1, Some("dee"))], RowState::New),
            row(&[], &[], RowState::New),
        ];
        assert_eq!(
            statements(&table, &columns, &[0], &rows),
            [
                r#"UPDATE "users" SET "id" = '20', "note" = NULL WHERE "id" = '2'"#,
                r#"DELETE FROM "users" WHERE "id" = '3'"#,
                r#"INSERT INTO "users" ("name") VALUES ('dee')"#,
                r#"INSERT INTO "users" DEFAULT VALUES"#,
            ]
        );
    }

    #[test]
    fn now_is_written_the_way_the_column_type_takes_it() {
        let now = "2026-01-02T03:04:05.678Z".parse().expect("a time");
        for (type_name, expected) in [
            ("timestamp with time zone", Some("2026-01-02 03:04:05+00")),
            ("timestamp without time zone", Some("2026-01-02 03:04:05")),
            ("time with time zone", Some("03:04:05+00")),
            ("time without time zone", Some("03:04:05")),
            ("DATETIME", Some("2026-01-02 03:04:05")),
            ("TIMESTAMP(6)", Some("2026-01-02 03:04:05")),
            ("date", Some("2026-01-02")),
            ("daterange", None),
            ("interval", None),
            ("text", None),
            ("", None),
        ] {
            assert_eq!(now_as(type_name, now).as_deref(), expected, "{type_name}");
        }
    }

    #[test]
    fn nanoid_columns_are_told_by_length() {
        let (one, other) = (nanoid(), nanoid());
        assert_ne!(one, other);
        assert!(one
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c)));
        let holds =
            |type_name: &str, values: &[&str]| holds_nanoids(type_name, values.iter().copied());
        assert!(holds("text", &[&one, &other]));
        assert!(!holds("text", &[&one, "short"]));
        // The values say more than the declared length.
        assert!(!holds("varchar(21)", &["0912345678"]));
        assert!(holds("character varying(21)", &[]));
        assert!(holds("VARCHAR(21)", &[]));
        assert!(!holds("varchar(210)", &[]));
        assert!(!holds("text", &[]));
    }

    #[test]
    fn a_csv_becomes_inserts_of_the_columns_its_header_names() {
        let table = TableRef {
            schema: None,
            name: "users".to_string(),
        };
        let columns = ["id".to_string(), "name".to_string(), "note".to_string()];
        let csv = "Name,note\r\nann,\r\n\"bo, jr\",\"\"\r\n";
        let lines = crate::ui::views::selection::parse_csv(csv);
        let rows = imported_rows(&columns, &lines).expect("rows");
        // `id` is left out, so the database fills it in.
        assert_eq!(
            statements(&table, &columns, &[0], &rows),
            [
                r#"INSERT INTO "users" ("name", "note") VALUES ('ann', NULL)"#,
                r#"INSERT INTO "users" ("name", "note") VALUES ('bo, jr', '')"#,
            ]
        );

        let lines = crate::ui::views::selection::parse_csv("name,age\nann,3\n");
        assert!(imported_rows(&columns, &lines).is_err(), "no column age");
        let lines = crate::ui::views::selection::parse_csv("name,note\nann\n");
        assert!(imported_rows(&columns, &lines).is_err(), "a short line");
    }

    #[test]
    fn a_save_fails_unless_every_statement_changed_one_row() {
        let result = |sql: &str, outcome: Outcome| StatementResult {
            sql: sql.to_string(),
            outcome,
            elapsed: Duration::ZERO,
        };
        let begin = || result("BEGIN", Outcome::Affected(0));
        let commit = || result("COMMIT", Outcome::Affected(0));
        let update = |count: u64| result("UPDATE t SET x = 1", Outcome::Affected(count));

        assert_eq!(save_failure(&[begin(), update(1), commit()], 1), None);
        assert!(save_failure(&[begin(), update(0), commit()], 1).is_some());
        assert!(save_failure(&[begin(), update(3), commit()], 1).is_some());
        let error = Outcome::Error {
            message: "constraint failed".to_string(),
            position: None,
        };
        assert_eq!(
            save_failure(&[begin(), result("UPDATE", error)], 1).as_deref(),
            Some("constraint failed")
        );
        assert!(save_failure(&[begin(), update(1)], 2).is_some());
    }
}
