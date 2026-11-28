use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::{
    Disableable as _, Icon, IconName, Root, Sizable, StyledExt, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, PopupMenuItem},
    sidebar::{
        Sidebar, SidebarCollapsible, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
        SidebarToggleButton,
    },
    switch::Switch,
    v_flex,
};

use rv_core::{
    AddressBook, ConnectRequest, Connection, ConnectionId, EncryptionMode, QualityPreset,
    StoreError, delete_password, load_password, parse_server, save_password,
};

use crate::actions::*;
use crate::i18n::{Language, Message};
use crate::session_window;
use crate::theme;
use crate::update::{self, Installation, Release};

/// Window body: address book plus GPUI Component overlay layers.
///
/// Dialogs must not be painted from inside `AddressBookApp::render` — the
/// dialog builder would `read` that entity while it is still being updated.
pub struct WindowRoot {
    address_book: Entity<AddressBookApp>,
}

impl WindowRoot {
    pub fn new(address_book: Entity<AddressBookApp>) -> Self {
        Self { address_book }
    }
}

impl Render for WindowRoot {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .child(self.address_book.clone())
            .children(Root::render_dialog_layer(window, cx))
            .children(Root::render_notification_layer(window, cx))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Grid,
    List,
}

#[derive(Clone, PartialEq, Eq)]
enum SidebarFilter {
    All,
    Recents,
    Label(String),
}

impl SidebarFilter {
    fn title(&self, lang: Language) -> String {
        match self {
            Self::All => lang.text("All connections", "所有连接").into(),
            Self::Recents => lang.text("Recents", "最近连接").into(),
            Self::Label(l) => l.clone(),
        }
    }
}

#[derive(Clone)]
enum Modal {
    None,
    Connection,
    DeleteConfirm { id: ConnectionId, name: String },
    Preferences,
}

enum UpdateState {
    Idle,
    Checking,
    Current,
    Available(Release),
    Installing,
    Installed,
    Failed(Message),
}

const CARD_WIDTH: Pixels = px(220.);
const THUMB_HEIGHT: Pixels = px(124.);

pub struct AddressBookApp {
    book: AddressBook,
    read_only: bool,
    search: Entity<InputState>,
    name_input: Entity<InputState>,
    server_input: Entity<InputState>,
    username_input: Entity<InputState>,
    password_input: Entity<InputState>,
    labels_input: Entity<InputState>,
    collapsed: bool,
    view_mode: ViewMode,
    filter: SidebarFilter,
    selected: Option<ConnectionId>,
    remember_password: bool,
    encryption: EncryptionMode,
    quality: QualityPreset,
    view_only: bool,
    shared: bool,
    editing: Option<ConnectionId>,
    modal: Modal,
    status: Message,
    credential_busy: bool,
    installation: Result<Installation, String>,
    update: UpdateState,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl AddressBookApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut status = Message::new("Ready", "就绪");
        let mut read_only = false;
        let book = match rv_core::StorePaths::default_dir()
            .and_then(AddressBook::load_or_quarantine)
        {
            Ok((book, warnings)) => {
                for w in &warnings {
                    tracing::warn!("{w}");
                }
                if let Some(w) = warnings.first() {
                    status = Message::new(w.clone(), format!("地址簿数据警告：{w}"));
                }
                book
            }
            Err(e) => {
                tracing::warn!("address book unavailable: {e}");
                read_only = true;
                status = Message::new(
                    format!("Address book unavailable ({e}); changes will not be saved"),
                    format!("地址簿不可用（{e}），更改将无法保存"),
                );
                let scratch = std::env::temp_dir().join(format!("rv-{}", std::process::id()));
                AddressBook::load(rv_core::StorePaths::in_dir(scratch)).expect("temp address book")
            }
        };

        Self::with_book(book, read_only, status, window, cx)
    }

    fn with_book(
        book: AddressBook,
        read_only: bool,
        status: Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        theme::apply(book.prefs().theme, window, cx);
        let lang = Language::resolve(book.prefs().language);
        lang.apply(cx);

        let [
            search_hint,
            name_hint,
            username_hint,
            password_hint,
            labels_hint,
        ] = lang.placeholders();
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(search_hint)
                .clean_on_escape()
        });
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder(name_hint));
        let server_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("host, host:1, host::5901, [::1]:5900")
        });
        let username_input = cx.new(|cx| InputState::new(window, cx).placeholder(username_hint));
        let password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(password_hint)
                .masked(true)
        });
        let labels_input = cx.new(|cx| InputState::new(window, cx).placeholder(labels_hint));

        let mut subscriptions = Vec::new();
        for input in [
            &name_input,
            &server_input,
            &username_input,
            &password_input,
            &labels_input,
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, _, ev: &InputEvent, window, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. })
                        && matches!(this.modal, Modal::Connection)
                    {
                        this.submit_connect(true, window, cx);
                    }
                },
            ));
        }
        let this = cx.entity().downgrade();
        subscriptions.push(window.observe_window_appearance(move |window, cx| {
            if let Some(this) = this.upgrade() {
                let pref = this.read(cx).book.prefs().theme;
                theme::apply(pref, window, cx);
            }
        }));

        let focus = cx.focus_handle();
        focus.focus(window, cx);

        Self {
            book,
            read_only,
            search,
            name_input,
            server_input,
            username_input,
            password_input,
            labels_input,
            collapsed: false,
            view_mode: ViewMode::Grid,
            filter: SidebarFilter::All,
            selected: None,
            remember_password: true,
            encryption: EncryptionMode::LetServerChoose,
            quality: QualityPreset::Auto,
            view_only: false,
            shared: true,
            editing: None,
            modal: Modal::None,
            status,
            credential_busy: false,
            installation: Installation::current().map_err(|error| error.to_string()),
            update: UpdateState::Idle,
            focus,
            _subscriptions: subscriptions,
        }
    }

    fn persist(&mut self) {
        if self.read_only {
            return;
        }
        if let Err(e) = self.book.save() {
            self.status = Message::new(format!("Save failed: {e}"), format!("保存失败：{e}"));
        }
    }

    fn set_status(&mut self, text: Message, cx: &mut Context<Self>) {
        self.status = text;
        cx.notify();
    }

    fn query(&self, cx: &App) -> String {
        self.search.read(cx).value().to_string()
    }

    fn visible(&self, cx: &App) -> Vec<Connection> {
        let q = self.query(cx);
        match &self.filter {
            SidebarFilter::All => self.book.filtered(&q, None),
            SidebarFilter::Recents => {
                let matching: HashSet<ConnectionId> =
                    self.book.filtered(&q, None).iter().map(|c| c.id).collect();
                self.book
                    .recents(20)
                    .into_iter()
                    .filter(|c| matching.contains(&c.id))
                    .collect()
            }
            SidebarFilter::Label(label) => self.book.filtered(&q, Some(label)),
        }
    }

    fn open_editor(
        &mut self,
        conn: Option<&Connection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.credential_busy {
            return;
        }
        let (name, server, username, labels) = match conn {
            Some(c) => (
                c.name.clone(),
                c.server_display(),
                c.username.clone().unwrap_or_default(),
                c.labels.join(", "),
            ),
            None => Default::default(),
        };
        self.editing = conn.map(|c| c.id);
        self.encryption = conn.map_or(EncryptionMode::LetServerChoose, |c| c.encryption);
        self.quality = conn.map_or(QualityPreset::Auto, |c| c.quality);
        self.view_only = conn.is_some_and(|c| c.view_only);
        self.shared = conn.is_none_or(|c| c.shared);
        self.remember_password = conn.is_none_or(|c| c.remember_password);
        self.name_input
            .update(cx, |s, cx| s.set_value(name, window, cx));
        self.server_input
            .update(cx, |s, cx| s.set_value(server, window, cx));
        self.username_input
            .update(cx, |s, cx| s.set_value(username, window, cx));
        self.password_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.labels_input
            .update(cx, |s, cx| s.set_value(labels, window, cx));
        self.modal = Modal::Connection;
        let first = if conn.is_some() {
            &self.name_input
        } else {
            &self.server_input
        };
        first.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn on_new(&mut self, _: &NewConnection, window: &mut Window, cx: &mut Context<Self>) {
        self.open_editor(None, window, cx);
    }

    fn on_properties(&mut self, _: &OpenProperties, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.selected.and_then(|id| self.book.get(id).cloned()) else {
            self.set_status(
                Message::new("Select a connection first", "请先选择连接"),
                cx,
            );
            return;
        };
        self.open_editor(Some(&conn), window, cx);
    }

    fn on_duplicate(&mut self, _: &DuplicateSelected, _: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.selected.and_then(|id| self.book.get(id).cloned()) else {
            return;
        };
        let mut copy = conn;
        copy.id = ConnectionId::new();
        copy.name = match Language::current(cx) {
            Language::English => format!("{} copy", copy.name),
            Language::Chinese => format!("{}的副本", copy.name),
        };
        copy.last_connected = None;
        copy.remember_password = false;
        self.selected = Some(copy.id);
        self.book.upsert(copy);
        self.persist();
        cx.notify();
    }

    fn submit_connect(&mut self, connect: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.credential_busy {
            return;
        }
        let name = self.name_input.read(cx).value().to_string();
        let server = self.server_input.read(cx).value().to_string();
        let username = self.username_input.read(cx).value().trim().to_string();
        let password = self.password_input.read(cx).unmask_value().to_string();
        let labels = parse_labels(&self.labels_input.read(cx).value());
        let (host, port) = match parse_server(&server) {
            Ok(v) => v,
            Err(e) => {
                self.set_status(Language::server_error(e), cx);
                return;
            }
        };
        let mut conn = self
            .editing
            .and_then(|id| self.book.get(id).cloned())
            .unwrap_or_else(|| Connection::new(&name, &host, port));
        conn.name = if name.trim().is_empty() {
            format!("{host}:{port}")
        } else {
            name.trim().to_string()
        };
        conn.host = host;
        conn.port = port;
        conn.username = (!username.is_empty()).then_some(username);
        conn.labels = labels;
        conn.encryption = self.encryption;
        conn.quality = self.quality;
        conn.view_only = self.view_only;
        conn.shared = self.shared;
        let forget_password = conn.remember_password && !self.remember_password;
        conn.remember_password = self.remember_password;
        let id = conn.id;
        let remember = conn.remember_password;
        self.credential_busy = true;
        self.set_status(Message::new("Preparing connection…", "正在准备连接…"), cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if forget_password {
                        delete_password(id)?;
                    }
                    if remember && !password.is_empty() {
                        save_password(id, &password)?;
                    }
                    if remember && password.is_empty() && connect {
                        load_password(id)
                    } else {
                        Ok((!password.is_empty()).then_some(password))
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.credential_busy = false;
                match result {
                    Ok(password) => this.finish_submit(conn, password, connect, window, cx),
                    Err(error) => this.set_status(credential_error(error), cx),
                }
            });
        })
        .detach();
    }

    fn finish_submit(
        &mut self,
        mut conn: Connection,
        password: Option<String>,
        connect: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let req = ConnectRequest::from_connection(&conn, password);
        if connect {
            conn.last_connected = Some(unix_now());
        }
        self.selected = Some(conn.id);
        self.modal = Modal::None;
        self.password_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        let saved_name = conn.name.clone();
        self.book.upsert(conn);
        self.persist();
        if let SidebarFilter::Label(label) = &self.filter
            && !self
                .selected
                .and_then(|id| self.book.get(id))
                .is_some_and(|c| c.labels.contains(label))
        {
            self.filter = SidebarFilter::All;
        }
        if connect {
            self.launch(req, cx);
        } else {
            self.set_status(
                Message::new(
                    format!("Saved {saved_name}"),
                    format!("已保存 {saved_name}"),
                ),
                cx,
            );
        }
        self.focus.focus(window, cx);
    }

    fn on_connect(&mut self, _: &ConnectSelected, window: &mut Window, cx: &mut Context<Self>) {
        match self.modal.clone() {
            Modal::Connection => self.submit_connect(true, window, cx),
            Modal::DeleteConfirm { id, .. } => self.confirm_delete(id, cx),
            Modal::Preferences => self.close_modal(cx),
            Modal::None => {
                let Some(id) = self.selected else {
                    self.set_status(
                        Message::new("Select a connection to connect", "请选择要连接的条目"),
                        cx,
                    );
                    return;
                };
                self.connect_id(id, cx);
            }
        }
    }

    fn connect_id(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        if self.credential_busy {
            return;
        }
        let Some(conn) = self.book.get(id) else {
            return;
        };
        let remember = conn.remember_password;
        self.credential_busy = true;
        self.set_status(
            if remember {
                Message::new("Unlocking saved password…", "正在解锁已保存的密码…")
            } else {
                Message::new("Preparing connection…", "正在准备连接…")
            },
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if remember {
                        load_password(id)
                    } else {
                        Ok(None)
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.credential_busy = false;
                match result {
                    Ok(password) => {
                        let Some(mut conn) = this.book.get(id).cloned() else {
                            this.set_status(
                                Message::new("Connection no longer exists", "连接已不存在"),
                                cx,
                            );
                            return;
                        };
                        conn.last_connected = Some(unix_now());
                        let req = ConnectRequest::from_connection(&conn, password);
                        this.book.upsert(conn);
                        this.persist();
                        this.launch(req, cx);
                    }
                    Err(error) => this.set_status(credential_error(error), cx),
                }
            });
        })
        .detach();
    }

    fn launch(&mut self, req: ConnectRequest, cx: &mut Context<Self>) {
        let title = req.display_name().to_string();
        self.status = Message::new(
            format!("Connecting to {title}…"),
            format!("正在连接 {title}…"),
        );
        let prefs = self.book.prefs();
        let options = session_window::SessionOptions {
            scale: prefs.default_scale,
            pin_toolbar: prefs.pin_toolbar,
            menu_key: prefs.menu_key.clone(),
            hide_shots: prefs.hide_screenshots,
            thumb_path: req.connection_id.map(|id| self.book.paths().thumb_path(id)),
        };
        session_window::open(req, title, options, cx);
        cx.notify();
    }

    /// Connect to a command-line target. Reuses a saved entry with the same
    /// host and port; otherwise connects ad hoc without touching the book.
    pub fn connect_target(&mut self, target: &str, _: &mut Window, cx: &mut Context<Self>) {
        match parse_server(target) {
            Ok((host, port)) => {
                let existing = self
                    .book
                    .connections()
                    .iter()
                    .find(|c| c.host.eq_ignore_ascii_case(&host) && c.port == port)
                    .map(|c| c.id);
                if let Some(id) = existing {
                    self.selected = Some(id);
                    self.connect_id(id, cx);
                } else {
                    let conn = Connection::new("", &host, port);
                    let mut req = ConnectRequest::from_connection(&conn, None);
                    req.connection_id = None;
                    self.launch(req, cx);
                }
            }
            Err(e) => self.set_status(Language::server_error(e), cx),
        }
    }

    fn ask_delete(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        if self.credential_busy {
            return;
        }
        let name = self
            .book
            .get(id)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| {
                Language::current(cx)
                    .text("this connection", "此连接")
                    .into()
            });
        self.selected = Some(id);
        self.modal = Modal::DeleteConfirm { id, name };
        cx.notify();
    }

    fn confirm_delete(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        match self.book.remove(id) {
            Ok(()) => {
                if self.selected == Some(id) {
                    self.selected = None;
                }
                self.persist();
                self.status = Message::new("Connection removed", "已删除连接");
                if let SidebarFilter::Label(label) = &self.filter
                    && !self.book.labels().contains(label)
                {
                    self.filter = SidebarFilter::All;
                }
            }
            Err(e) => {
                self.status = Message::new(format!("Delete failed: {e}"), format!("删除失败：{e}"));
            }
        }
        self.modal = Modal::None;
        cx.notify();
    }

    fn close_modal(&mut self, cx: &mut Context<Self>) {
        if self.credential_busy {
            return;
        }
        self.modal = Modal::None;
        cx.notify();
    }

    fn on_close_modal(&mut self, _: &CloseModal, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.modal, Modal::None) {
            return;
        }
        self.close_modal(cx);
        self.focus.focus(window, cx);
    }

    fn on_delete(&mut self, _: &DeleteSelected, window: &mut Window, cx: &mut Context<Self>) {
        match self.modal.clone() {
            Modal::DeleteConfirm { id, .. } => self.confirm_delete(id, cx),
            Modal::None => {
                if self.search.focus_handle(cx).is_focused(window) {
                    return;
                }
                let Some(id) = self.selected else {
                    self.set_status(
                        Message::new("Select a connection to delete", "请选择要删除的连接"),
                        cx,
                    );
                    return;
                };
                self.ask_delete(id, cx);
            }
            _ => {}
        }
    }

    fn on_prefs(&mut self, _: &OpenPreferences, _: &mut Window, cx: &mut Context<Self>) {
        self.modal = Modal::Preferences;
        cx.notify();
    }

    pub fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update,
            UpdateState::Checking | UpdateState::Installing | UpdateState::Installed
        ) {
            return;
        }
        self.update = UpdateState::Checking;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async { update::check() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.update = match result {
                    Ok(Some(release)) => UpdateState::Available(release),
                    Ok(None) => UpdateState::Current,
                    Err(error) => UpdateState::Failed(Message::new(
                        format!("Could not check for updates: {error:#}"),
                        format!("检查更新失败：{error:#}"),
                    )),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn update_clicked(&mut self, cx: &mut Context<Self>) {
        let UpdateState::Available(release) = &self.update else {
            self.check_for_updates(cx);
            return;
        };
        let installation = match &self.installation {
            Ok(installation) => installation.clone(),
            Err(error) => {
                self.update = UpdateState::Failed(Message::new(
                    format!("Cannot update this installation: {error}"),
                    format!("无法更新当前安装：{error}"),
                ));
                cx.notify();
                return;
            }
        };
        let release = release.clone();
        self.update = UpdateState::Installing;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { installation.install(&release) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.update = match result {
                    Ok(()) => UpdateState::Installed,
                    Err(error) => UpdateState::Failed(Message::new(
                        format!("Could not install update: {error:#}"),
                        format!("安装更新失败：{error:#}"),
                    )),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn cycle_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pref = self.book.prefs().language.cycle();
        self.book.prefs_mut().language = pref;
        self.persist();
        let lang = Language::resolve(pref);
        lang.apply(cx);
        for (input, text) in [
            &self.search,
            &self.name_input,
            &self.username_input,
            &self.password_input,
            &self.labels_input,
        ]
        .into_iter()
        .zip(lang.placeholders())
        {
            input.update(cx, |input, cx| input.set_placeholder(text, window, cx));
        }
        cx.notify();
    }

    fn on_toggle_view(&mut self, _: &ToggleViewMode, _: &mut Window, cx: &mut Context<Self>) {
        self.view_mode = match self.view_mode {
            ViewMode::Grid => ViewMode::List,
            ViewMode::List => ViewMode::Grid,
        };
        cx.notify();
    }

    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.collapsed = !self.collapsed;
        cx.notify();
    }

    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |s, cx| s.focus(window, cx));
    }

    fn select(&mut self, id: ConnectionId, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(id);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = Language::current(cx);
        let labels = self.book.labels();
        let filter = self.filter.clone();
        let total = self.book.connections().len();
        let recent = self.book.recents(20).len();
        Sidebar::new("rv-sidebar")
            .collapsible(SidebarCollapsible::Icon)
            .collapsed(self.collapsed)
            .w(theme::sidebar_width())
            .bg(theme::sidebar(cx))
            .header(SidebarHeader::new().child(
                h_flex().gap_2().items_center().child(logo_mark(cx)).when(
                    !self.collapsed,
                    |this| {
                        this.child(
                            v_flex()
                                .child(div().text_color(theme::ink(cx)).font_semibold().child("RV"))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::muted(cx))
                                        .child(lang.text("Address Book", "地址簿")),
                                ),
                        )
                    },
                ),
            ))
            .child(
                SidebarGroup::new(lang.text("Browse", "浏览")).child(
                    SidebarMenu::new().children([
                        SidebarMenuItem::new(count_label(
                            lang.text("All connections", "所有连接"),
                            total,
                        ))
                        .icon(IconName::LayoutDashboard)
                        .active(filter == SidebarFilter::All)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.filter = SidebarFilter::All;
                            cx.notify();
                        })),
                        SidebarMenuItem::new(count_label(lang.text("Recents", "最近连接"), recent))
                            .icon(IconName::Calendar)
                            .active(filter == SidebarFilter::Recents)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.filter = SidebarFilter::Recents;
                                cx.notify();
                            })),
                    ]),
                ),
            )
            .when(!labels.is_empty(), |side| {
                side.child(SidebarGroup::new(lang.text("Labels", "标签")).child(
                    SidebarMenu::new().children(labels.into_iter().map(|label| {
                        let selected = matches!(&filter, SidebarFilter::Label(l) if l == &label);
                        let count = self.book.filtered("", Some(&label)).len();
                        let label_for_click = label.clone();
                        SidebarMenuItem::new(count_label(&label, count))
                            .icon(IconName::Star)
                            .active(selected)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.filter = SidebarFilter::Label(label_for_click.clone());
                                cx.notify();
                            }))
                    })),
                ))
            })
    }

    fn render_card(&self, conn: &Connection, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = Language::current(cx);
        let id = conn.id;
        let selected = self.selected == Some(id);
        let hide = self.book.prefs().hide_screenshots;
        let thumb = self.book.paths().thumb_path(id);
        let name = conn.name.clone();
        let host = conn.server_display();
        let accent = theme::accent(cx);
        let hover_bg = theme::hover(cx);
        let last = conn.last_connected.map(|ts| relative_time(ts, lang));

        v_flex()
            .id(ElementId::from(format!("card-{id}")))
            .w(CARD_WIDTH)
            .rounded_lg()
            .border_1()
            .border_color(if selected { accent } else { theme::line(cx) })
            .bg(if selected {
                theme::selected(cx)
            } else {
                theme::card(cx)
            })
            .when(!selected, |this| {
                this.hover(|s| s.bg(hover_bg).border_color(accent))
            })
            .shadow_sm()
            .overflow_hidden()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, window, cx| this.select(id, window, cx)),
            )
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                // Otherwise the click reaches the content area, which clears
                // the selection again.
                cx.stop_propagation();
                this.select(id, window, cx);
                if ev.click_count() >= 2 {
                    this.connect_id(id, cx);
                }
            }))
            .context_menu(connection_menu(cx.entity(), id))
            .child(
                div()
                    .relative()
                    .h(THUMB_HEIGHT)
                    .w_full()
                    .bg(theme::thumb_bg(cx))
                    .items_center()
                    .justify_center()
                    .flex()
                    .child(if !hide && thumb.exists() {
                        img(thumb)
                            .size_full()
                            .object_fit(ObjectFit::Cover)
                            .into_any_element()
                    } else {
                        Icon::new(IconName::Frame)
                            .size_8()
                            .text_color(theme::muted(cx))
                            .into_any_element()
                    })
                    .child(
                        div().absolute().top_1().right_1().child(
                            Button::new(SharedString::from(format!("card-del-{id}")))
                                .ghost()
                                .icon(IconName::Delete)
                                .xsmall()
                                .tooltip(lang.text("Delete connection", "删除连接"))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.ask_delete(id, cx);
                                })),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_0p5()
                    .child(
                        div()
                            .font_semibold()
                            .text_color(theme::ink(cx))
                            .text_ellipsis()
                            .child(name),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::muted(cx))
                            .text_ellipsis()
                            .child(host),
                    )
                    .when(last.is_some() || !conn.labels.is_empty(), |this| {
                        this.child(
                            h_flex()
                                .mt_1()
                                .gap_1()
                                .items_center()
                                .flex_wrap()
                                .children(conn.labels.iter().map(|l| label_chip(l, cx)))
                                .when_some(last, |this, last| {
                                    this.child(
                                        div().text_xs().text_color(theme::muted(cx)).child(last),
                                    )
                                }),
                        )
                    }),
            )
    }

    fn render_row(&self, conn: &Connection, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = Language::current(cx);
        let id = conn.id;
        let selected = self.selected == Some(id);
        let hover_bg = theme::hover(cx);
        h_flex()
            .id(ElementId::from(format!("row-{id}")))
            .w_full()
            .px_3()
            .py_2()
            .gap_3()
            .rounded_md()
            .items_center()
            .bg(if selected {
                theme::selected(cx)
            } else {
                theme::card(cx)
            })
            .when(!selected, |this| this.hover(|s| s.bg(hover_bg)))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, window, cx| this.select(id, window, cx)),
            )
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                // Otherwise the click reaches the content area, which clears
                // the selection again.
                cx.stop_propagation();
                this.select(id, window, cx);
                if ev.click_count() >= 2 {
                    this.connect_id(id, cx);
                }
            }))
            .context_menu(connection_menu(cx.entity(), id))
            .child(Icon::new(IconName::Network).text_color(theme::accent(cx)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .font_semibold()
                            .text_ellipsis()
                            .child(conn.name.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::muted(cx))
                            .text_ellipsis()
                            .child(conn.server_display()),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .children(conn.labels.iter().map(|l| label_chip(l, cx))),
            )
            .child(
                div()
                    .w(px(90.))
                    .text_xs()
                    .text_right()
                    .text_color(theme::muted(cx))
                    .child(
                        conn.last_connected
                            .map(|ts| relative_time(ts, lang))
                            .unwrap_or_default(),
                    ),
            )
            .child(
                Button::new(SharedString::from(format!("row-del-{id}")))
                    .ghost()
                    .icon(IconName::Delete)
                    .xsmall()
                    .tooltip(lang.text("Delete connection", "删除连接"))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ask_delete(id, cx);
                    })),
            )
    }

    fn render_new_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = Language::current(cx);
        let accent = theme::accent(cx);
        v_flex()
            .id("card-new")
            .w(CARD_WIDTH)
            .rounded_lg()
            .border_1()
            .border_dashed()
            .border_color(theme::line(cx))
            .hover(|s| s.border_color(accent))
            .cursor_pointer()
            .overflow_hidden()
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.on_new(&NewConnection, window, cx);
            }))
            .child(
                div()
                    .h(THUMB_HEIGHT)
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(IconName::Plus).size_8().text_color(accent)),
            )
            .child(
                v_flex().px_3().py_2().gap_0p5().child(
                    div()
                        .font_semibold()
                        .text_color(theme::ink(cx))
                        .child(lang.text("New connection", "新建连接")),
                ),
            )
    }

    fn render_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = Language::current(cx);
        let (title, subtitle): (&str, Option<String>) = match &self.modal {
            Modal::Connection => {
                if self.editing.is_some() {
                    (lang.text("Connection properties", "连接属性"), None)
                } else {
                    (lang.text("New connection", "新建连接"), None)
                }
            }
            Modal::DeleteConfirm { name, .. } => (
                lang.text("Delete connection", "删除连接"),
                Some(match lang {
                    Language::English => format!("Remove “{name}” from the address book?"),
                    Language::Chinese => format!("从地址簿中删除“{name}”？"),
                }),
            ),
            Modal::Preferences => (lang.text("Preferences", "偏好设置"), None),
            Modal::None => return div().into_any_element(),
        };

        let body: AnyElement = match &self.modal {
            Modal::Connection => v_flex()
                .gap_3()
                .child(field(
                    lang.text("VNC server", "VNC 服务器"),
                    Input::new(&self.server_input),
                    cx,
                ))
                .child(field(
                    lang.text("Name", "名称"),
                    Input::new(&self.name_input),
                    cx,
                ))
                .child(field(
                    lang.text("Username", "用户名"),
                    Input::new(&self.username_input),
                    cx,
                ))
                .child(field(
                    lang.text("Password", "密码"),
                    Input::new(&self.password_input),
                    cx,
                ))
                .when(self.editing.is_some() && self.remember_password, |this| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(theme::muted(cx))
                            .child(lang.text(
                                "Leave the password blank to keep the saved password.",
                                "留空以保留已保存的密码。",
                            )),
                    )
                })
                .child(field(
                    lang.text("Labels", "标签"),
                    Input::new(&self.labels_input),
                    cx,
                ))
                .child(connection_options(self, cx))
                .child(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .mt_1()
                        .child(
                            Button::new("modal-cancel")
                                .debug_selector(|| "modal-cancel".into())
                                .disabled(self.credential_busy)
                                .label(lang.text("Cancel", "取消"))
                                .on_click(cx.listener(|this, _, _, cx| this.close_modal(cx))),
                        )
                        .child(
                            Button::new("modal-save")
                                .debug_selector(|| "modal-save".into())
                                .disabled(self.credential_busy)
                                .outline()
                                .label(lang.text("Save", "保存"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_connect(false, window, cx)
                                })),
                        )
                        .child(
                            Button::new("modal-connect")
                                .debug_selector(|| "modal-connect".into())
                                .disabled(self.credential_busy)
                                .primary()
                                .label(lang.text("Connect", "连接"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_connect(true, window, cx)
                                })),
                        ),
                )
                .into_any_element(),
            Modal::DeleteConfirm { id, .. } => {
                let id = *id;
                v_flex()
                    .gap_3()
                    .child(div().text_sm().text_color(theme::muted(cx)).child(
                        lang.text("The saved password and desktop preview for this connection are removed too.", "此连接保存的密码和桌面预览也将一并删除。"),
                    ))
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("del-cancel")
                                    .label(lang.text("Cancel", "取消"))
                                    .on_click(cx.listener(|this, _, _, cx| this.close_modal(cx))),
                            )
                            .child(Button::new("del-ok").danger().label(lang.text("Delete", "删除")).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.confirm_delete(id, cx);
                                }),
                            )),
                    )
                    .into_any_element()
            }
            Modal::Preferences => v_flex()
                .gap_3()
                .child(prefs_body(self, cx))
                .child(
                    h_flex().justify_end().child(
                        Button::new("prefs-done")
                            .primary()
                            .label(lang.text("Done", "完成"))
                            .on_click(cx.listener(|this, _, _, cx| this.close_modal(cx))),
                    ),
                )
                .into_any_element(),
            Modal::None => div().into_any_element(),
        };

        div()
            .id("modal-overlay")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme::scrim())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| this.close_modal(cx)))
            .child(
                v_flex()
                    .id("modal-card")
                    .w(px(480.))
                    .max_h(relative(0.95))
                    .overflow_y_scroll()
                    .rounded_lg()
                    .bg(theme::card(cx))
                    .border_1()
                    .border_color(theme::line(cx))
                    .shadow_lg()
                    .p_5()
                    .gap_4()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_semibold()
                                    .text_color(theme::ink(cx))
                                    .child(title),
                            )
                            .when_some(subtitle, |this, s| {
                                this.child(div().text_sm().text_color(theme::ink(cx)).child(s))
                            }),
                    )
                    .child(body),
            )
            .into_any_element()
    }

    fn render_content(&self, items: &[Connection], cx: &mut Context<Self>) -> AnyElement {
        let query = self.query(cx);
        if items.is_empty() {
            return empty_state(&query, &self.filter, self.book.connections().is_empty(), cx)
                .into_any_element();
        }
        match self.view_mode {
            ViewMode::Grid => {
                let mut cards: Vec<AnyElement> = items
                    .iter()
                    .map(|c| self.render_card(c, cx).into_any_element())
                    .collect();
                cards.push(self.render_new_card(cx).into_any_element());
                div()
                    .id("grid")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .content_start()
                    .gap_4()
                    .pb_4()
                    .overflow_y_scroll()
                    .children(cards)
                    .into_any_element()
            }
            ViewMode::List => {
                let rows: Vec<AnyElement> = items
                    .iter()
                    .map(|c| self.render_row(c, cx).into_any_element())
                    .collect();
                v_flex()
                    .id("list")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .gap_1()
                    .p_1()
                    .mb_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme::line(cx))
                    .bg(theme::card(cx))
                    .overflow_y_scroll()
                    .children(rows)
                    .into_any_element()
            }
        }
    }
}

impl Focusable for AddressBookApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for AddressBookApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = Language::current(cx);
        let items = self.visible(cx);
        let has_selection = self.selected.is_some();
        let count_text = match items.len() {
            1 => lang.text("1 connection", "1 个连接").to_string(),
            n => match lang {
                Language::English => format!("{n} connections"),
                Language::Chinese => format!("{n} 个连接"),
            },
        };

        v_flex()
            .id("address-book")
            .relative()
            .size_full()
            .bg(theme::surface(cx))
            .text_color(theme::ink(cx))
            .key_context("AddressBook")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::on_new))
            .on_action(cx.listener(Self::on_connect))
            .on_action(cx.listener(Self::on_delete))
            .on_action(cx.listener(Self::on_prefs))
            .on_action(cx.listener(Self::on_toggle_view))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_properties))
            .on_action(cx.listener(Self::on_duplicate))
            .on_action(cx.listener(Self::on_close_modal))
            .on_action(|_: &QuitApp, _, cx| cx.quit())
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .pr_3()
                        .items_center()
                        .gap_2()
                        .child(
                            SidebarToggleButton::new()
                                .collapsed(self.collapsed)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.collapsed = !this.collapsed;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .font_semibold()
                                .text_color(theme::ink(cx))
                                .child(lang.text("RV Viewer", "RV 查看器")),
                        ),
                ),
            )
            .child(
                h_flex()
                    .h(px(48.))
                    .px_3()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(theme::line(cx))
                    .bg(theme::card(cx))
                    .child(
                        div().w(px(280.)).child(
                            Input::new(&self.search)
                                .prefix(Icon::new(IconName::Search).text_color(theme::muted(cx))),
                        ),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("view-mode")
                            .ghost()
                            .icon(if self.view_mode == ViewMode::Grid {
                                IconName::Menu
                            } else {
                                IconName::LayoutDashboard
                            })
                            .tooltip(if self.view_mode == ViewMode::Grid {
                                lang.text("Show as list (⌘L)", "列表视图（⌘L）")
                            } else {
                                lang.text("Show as grid (⌘L)", "网格视图（⌘L）")
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_toggle_view(&ToggleViewMode, window, cx);
                            })),
                    )
                    .child(
                        Button::new("prefs")
                            .ghost()
                            .icon(IconName::Settings)
                            .tooltip(if matches!(self.update, UpdateState::Available(_)) {
                                lang.text(
                                    "Update available · Preferences (⌘,)",
                                    "有可用更新 · 偏好设置（⌘,）",
                                )
                            } else {
                                lang.text("Preferences (⌘,)", "偏好设置（⌘,）")
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_prefs(&OpenPreferences, window, cx);
                            })),
                    )
                    .child(toolbar_sep(cx))
                    .child(
                        Button::new("props")
                            .ghost()
                            .icon(IconName::Info)
                            .label(lang.text("Properties", "属性"))
                            .tooltip(
                                lang.text(
                                    "Edit the selected connection (⌘I)",
                                    "编辑选中的连接（⌘I）",
                                ),
                            )
                            .disabled(!has_selection)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_properties(&OpenProperties, window, cx);
                            })),
                    )
                    .child(
                        Button::new("delete")
                            .ghost()
                            .icon(IconName::Delete)
                            .label(lang.text("Delete", "删除"))
                            .tooltip(
                                lang.text(
                                    "Delete the selected connection (⌫)",
                                    "删除选中的连接（⌫）",
                                ),
                            )
                            .disabled(!has_selection)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(id) = this.selected {
                                    this.ask_delete(id, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("connect")
                            .outline()
                            .icon(IconName::Play)
                            .label(lang.text("Connect", "连接"))
                            .tooltip(
                                lang.text(
                                    "Connect to the selected entry (↩)",
                                    "连接到选中的条目（↩）",
                                ),
                            )
                            .disabled(!has_selection || self.credential_busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_connect(&ConnectSelected, window, cx);
                            })),
                    )
                    .child(
                        Button::new("new")
                            .primary()
                            .icon(IconName::Plus)
                            .label(lang.text("New connection", "新建连接"))
                            .tooltip("⌘N")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_new(&NewConnection, window, cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(cx))
                    .child(
                        v_flex()
                            .id("content")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .px_4()
                            .pt_3()
                            .gap_3()
                            .on_click(cx.listener(|this, _, window, cx| {
                                // Click on the empty canvas: clear selection.
                                this.selected = None;
                                this.focus.focus(window, cx);
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .items_baseline()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_semibold()
                                            .child(self.filter.title(lang)),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme::muted(cx))
                                            .child(count_text),
                                    ),
                            )
                            .child(self.render_content(&items, cx)),
                    ),
            )
            .child(
                h_flex()
                    .h(px(28.))
                    .px_3()
                    .items_center()
                    .justify_between()
                    .border_t_1()
                    .border_color(theme::line(cx))
                    .bg(theme::card(cx))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::muted(cx))
                            .text_ellipsis()
                            .child(self.status.get(lang)),
                    )
                    .when(matches!(self.update, UpdateState::Available(_)), |this| {
                        this.child(div().text_xs().text_color(theme::muted(cx)).child(
                            lang.text("Update available in Preferences", "可在偏好设置中安装更新"),
                        ))
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::muted(cx))
                            .child(lang.text(
                                "Double-click to connect · ⌘N new · ⌘F search",
                                "双击连接 · ⌘N 新建 · ⌘F 搜索",
                            )),
                    ),
            )
            .when(!matches!(self.modal, Modal::None), |this| {
                this.child(self.render_modal(cx))
            })
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Human-friendly age of a unix timestamp.
fn relative_time(ts: i64, lang: Language) -> String {
    let delta = (unix_now() - ts).max(0);
    match delta {
        d if d < 60 => lang.text("just now", "刚刚").into(),
        d if d < 3600 => match lang {
            Language::English => format!("{} min ago", d / 60),
            Language::Chinese => format!("{} 分钟前", d / 60),
        },
        d if d < 86_400 => match lang {
            Language::English => format!("{} h ago", d / 3600),
            Language::Chinese => format!("{} 小时前", d / 3600),
        },
        d if d < 30 * 86_400 => match lang {
            Language::English => format!("{} d ago", d / 86_400),
            Language::Chinese => format!("{} 天前", d / 86_400),
        },
        d if d < 365 * 86_400 => match lang {
            Language::English => format!("{} mo ago", d / (30 * 86_400)),
            Language::Chinese => format!("{} 个月前", d / (30 * 86_400)),
        },
        d => match lang {
            Language::English => format!("{} y ago", d / (365 * 86_400)),
            Language::Chinese => format!("{} 年前", d / (365 * 86_400)),
        },
    }
}

fn parse_labels(text: &str) -> Vec<String> {
    let mut out: Vec<String> = text
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn count_label(name: &str, count: usize) -> SharedString {
    if count == 0 {
        name.to_string().into()
    } else {
        format!("{name}  ·  {count}").into()
    }
}

fn logo_mark(cx: &App) -> impl IntoElement {
    div()
        .size_8()
        .rounded_md()
        .bg(theme::accent(cx))
        .text_color(theme::accent_fg(cx))
        .flex()
        .items_center()
        .justify_center()
        .font_bold()
        .child("RV")
}

fn toolbar_sep(cx: &App) -> impl IntoElement {
    div().w(px(1.)).h(px(20.)).mx_1().bg(theme::line(cx))
}

fn label_chip(label: &str, cx: &App) -> impl IntoElement {
    div()
        .px_1p5()
        .rounded_sm()
        .text_xs()
        .bg(theme::selected(cx))
        .text_color(theme::accent(cx))
        .child(label.to_string())
}

fn field(label: &'static str, input: impl IntoElement, cx: &App) -> impl IntoElement {
    v_flex()
        .gap_1()
        .child(div().text_xs().text_color(theme::muted(cx)).child(label))
        .child(input)
}

/// One preference row: label on the left, control on the right.
fn setting_row(
    label: impl Into<SharedString>,
    control: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    h_flex()
        .justify_between()
        .items_center()
        .gap_3()
        .child(
            div()
                .text_sm()
                .text_color(theme::ink(cx))
                .child(label.into()),
        )
        .child(control)
}

fn connection_menu(
    book: Entity<AddressBookApp>,
    id: ConnectionId,
) -> impl Fn(
    gpui_component::menu::PopupMenu,
    &mut Window,
    &mut Context<gpui_component::menu::PopupMenu>,
) -> gpui_component::menu::PopupMenu {
    move |menu, _, cx| {
        let lang = Language::current(cx);
        let connect = book.clone();
        let props = book.clone();
        let dup = book.clone();
        let del = book.clone();
        menu.item(
            PopupMenuItem::new(lang.text("Connect", "连接")).on_click(move |_, _, cx| {
                connect.update(cx, |this, cx| {
                    this.selected = Some(id);
                    this.connect_id(id, cx);
                });
            }),
        )
        .item(
            PopupMenuItem::new(lang.text("Properties…", "属性…")).on_click(move |_, window, cx| {
                props.update(cx, |this, cx| {
                    this.selected = Some(id);
                    this.on_properties(&OpenProperties, window, cx);
                });
            }),
        )
        .item(
            PopupMenuItem::new(lang.text("Duplicate", "复制")).on_click(move |_, window, cx| {
                dup.update(cx, |this, cx| {
                    this.selected = Some(id);
                    this.on_duplicate(&DuplicateSelected, window, cx);
                });
            }),
        )
        .separator()
        .item(
            PopupMenuItem::new(lang.text("Delete…", "删除…")).on_click(move |_, _, cx| {
                del.update(cx, |this, cx| {
                    this.ask_delete(id, cx);
                });
            }),
        )
    }
}

fn connection_options(app: &AddressBookApp, cx: &mut Context<AddressBookApp>) -> impl IntoElement {
    let lang = Language::current(cx);
    v_flex()
        .gap_2()
        .pt_2()
        .border_t_1()
        .border_color(theme::line(cx))
        .child(setting_row(
            lang.text("Encryption", "加密"),
            Button::new("enc")
                .outline()
                .small()
                .label(lang.encryption(app.encryption))
                .tooltip(lang.text("Click to cycle", "点击切换"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.encryption = this.encryption.cycle();
                    cx.notify();
                })),
            cx,
        ))
        .child(setting_row(
            lang.text("Picture quality", "画质"),
            Button::new("qual")
                .outline()
                .small()
                .label(lang.quality(app.quality))
                .tooltip(lang.text("Click to cycle", "点击切换"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.quality = this.quality.cycle();
                    cx.notify();
                })),
            cx,
        ))
        .child(
            h_flex()
                .gap_4()
                .flex_wrap()
                .child(
                    Switch::new("remember")
                        .checked(app.remember_password)
                        .label(lang.text("Remember password", "记住密码"))
                        .on_click(cx.listener(|this, v: &bool, _, cx| {
                            this.remember_password = *v;
                            cx.notify();
                        })),
                )
                .child(
                    Switch::new("viewonly")
                        .checked(app.view_only)
                        .label(lang.text("View only", "仅查看"))
                        .on_click(cx.listener(|this, v: &bool, _, cx| {
                            this.view_only = *v;
                            cx.notify();
                        })),
                )
                .child(
                    Switch::new("shared")
                        .checked(app.shared)
                        .label(lang.text("Shared session", "共享会话"))
                        .on_click(cx.listener(|this, v: &bool, _, cx| {
                            this.shared = *v;
                            cx.notify();
                        })),
                ),
        )
}

fn prefs_body(app: &AddressBookApp, cx: &mut Context<AddressBookApp>) -> impl IntoElement {
    let lang = Language::current(cx);
    let prefs = app.book.prefs();
    let theme_pref = prefs.theme;
    let scale = prefs.default_scale;
    let pin = prefs.pin_toolbar;
    let hide = prefs.hide_screenshots;
    let menu_key = prefs.menu_key.to_ascii_uppercase();
    v_flex()
        .gap_3()
        .child(setting_row(
            lang.text("Language / 语言", "语言 / Language"),
            Button::new("language")
                .debug_selector(|| "language".into())
                .outline()
                .small()
                .label(lang.preference(prefs.language))
                .tooltip(lang.text("Click to cycle", "点击切换"))
                .on_click(cx.listener(|this, _, window, cx| this.cycle_language(window, cx))),
            cx,
        ))
        .child(setting_row(
            lang.text("Appearance", "外观"),
            Button::new("theme")
                .outline()
                .small()
                .icon(if theme::is_dark(cx) {
                    IconName::Moon
                } else {
                    IconName::Sun
                })
                .label(lang.theme(theme_pref))
                .on_click(cx.listener(|this, _, window, cx| {
                    let next = this.book.prefs().theme.cycle();
                    this.book.prefs_mut().theme = next;
                    this.persist();
                    theme::apply(next, window, cx);
                    cx.notify();
                })),
            cx,
        ))
        .child(setting_row(
            lang.text("Default scaling", "默认缩放"),
            Button::new("scale")
                .outline()
                .small()
                .label(lang.scale(scale))
                .on_click(cx.listener(|this, _, _, cx| {
                    let next = this.book.prefs().default_scale.cycle();
                    this.book.prefs_mut().default_scale = next;
                    this.persist();
                    cx.notify();
                })),
            cx,
        ))
        .child(setting_row(
            lang.text("Session menu key", "会话菜单按键"),
            Button::new("menukey")
                .outline()
                .small()
                .label(menu_key)
                .on_click(cx.listener(|this, _, _, cx| {
                    let next = match this.book.prefs().menu_key.as_str() {
                        "f8" => "f7",
                        "f7" => "f12",
                        _ => "f8",
                    };
                    this.book.prefs_mut().menu_key = next.into();
                    this.persist();
                    cx.notify();
                })),
            cx,
        ))
        .child(setting_row(
            lang.text("Pin the session toolbar", "固定会话工具栏"),
            Switch::new("pin")
                .checked(pin)
                .on_click(cx.listener(|this, v: &bool, _, cx| {
                    this.book.prefs_mut().pin_toolbar = *v;
                    this.persist();
                    cx.notify();
                })),
            cx,
        ))
        .child(setting_row(
            lang.text("Hide desktop previews", "隐藏桌面预览"),
            Switch::new("hide")
                .checked(hide)
                .on_click(cx.listener(|this, v: &bool, _, cx| {
                    this.book.prefs_mut().hide_screenshots = *v;
                    this.persist();
                    cx.notify();
                })),
            cx,
        ))
        .child(
            div()
                .pt_2()
                .border_t_1()
                .border_color(theme::line(cx))
                .child(
                    Button::new("forget")
                        .danger()
                        .outline()
                        .small()
                        .label(lang.text("Forget all passwords and previews", "清除所有密码和预览"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.credential_busy {
                                return;
                            }
                            match this.book.forget_sensitive() {
                                Ok(()) => {
                                    this.status = Message::new(
                                        "Passwords and previews removed",
                                        "已清除密码和预览",
                                    )
                                }
                                Err(e) => {
                                    this.status = Message::new(
                                        format!("Could not forget: {e}"),
                                        format!("清除失败：{e}"),
                                    )
                                }
                            }
                            cx.notify();
                        })),
                ),
        )
        .child(update_controls(app, cx))
}

fn update_controls(app: &AddressBookApp, cx: &mut Context<AddressBookApp>) -> impl IntoElement {
    let lang = Language::current(cx);
    let current = env!("CARGO_PKG_VERSION");
    let title = match lang {
        Language::English => format!("RV version {current}"),
        Language::Chinese => format!("RV 版本 {current}"),
    };
    let (button, status, disabled): (&str, Option<SharedString>, bool) = match &app.update {
        UpdateState::Idle => (lang.text("Check for updates", "检查更新"), None, false),
        UpdateState::Checking => (lang.text("Checking…", "正在检查…"), None, true),
        UpdateState::Current => (
            lang.text("Check again", "重新检查"),
            Some(lang.text("RV is up to date.", "RV 已是最新版本。").into()),
            false,
        ),
        UpdateState::Available(release) => {
            let version = &release.version;
            let status = match lang {
                Language::English => format!("RV {version} is available."),
                Language::Chinese => format!("RV {version} 已发布。"),
            };
            (
                lang.text("Install update", "安装更新"),
                Some(status.into()),
                false,
            )
        }
        UpdateState::Installing => (lang.text("Installing…", "正在安装…"), None, true),
        UpdateState::Installed => (
            lang.text("Update installed", "更新已安装"),
            Some(
                lang.text(
                    "Restart RV to finish updating.",
                    "重新打开 RV 即可完成更新。",
                )
                .into(),
            ),
            true,
        ),
        UpdateState::Failed(error) => (
            lang.text("Check again", "重新检查"),
            Some(error.get(lang)),
            false,
        ),
    };
    v_flex()
        .gap_1()
        .pt_2()
        .border_t_1()
        .border_color(theme::line(cx))
        .child(setting_row(
            title,
            Button::new("update")
                .outline()
                .small()
                .label(button)
                .disabled(disabled)
                .on_click(cx.listener(|this, _, _, cx| this.update_clicked(cx))),
            cx,
        ))
        .when_some(status, |this, status| {
            this.child(div().text_xs().text_color(theme::muted(cx)).child(status))
        })
}

fn credential_error(error: StoreError) -> Message {
    match error {
        StoreError::AuthenticationCancelled => Message::new(
            "Keychain authentication was cancelled",
            "已取消钥匙串身份验证",
        ),
        error => Message::new(error.to_string(), format!("无法访问已保存的凭据：{error}")),
    }
}

fn empty_state(
    query: &str,
    filter: &SidebarFilter,
    book_empty: bool,
    cx: &mut Context<AddressBookApp>,
) -> impl IntoElement {
    let lang = Language::current(cx);
    let (title, hint): (String, String) = if !query.trim().is_empty() {
        (
            match lang {
                Language::English => format!("No matches for “{}”", query.trim()),
                Language::Chinese => format!("找不到与“{}”匹配的连接", query.trim()),
            },
            lang.text(
                "Try another name, host, or label.",
                "请试试其他名称、主机或标签。",
            )
            .into(),
        )
    } else if book_empty {
        (
            lang.text("No connections yet", "还没有连接").into(),
            lang.text(
                "Create a connection to a VNC server on your network.",
                "新建连接以访问网络中的 VNC 服务器。",
            )
            .into(),
        )
    } else {
        match filter {
            SidebarFilter::Recents => (
                lang.text("Nothing recent", "没有最近连接").into(),
                lang.text(
                    "Connections you open show up here.",
                    "打开过的连接会出现在这里。",
                )
                .into(),
            ),
            SidebarFilter::Label(l) => (
                match lang {
                    Language::English => format!("No connections labelled “{l}”"),
                    Language::Chinese => format!("没有带“{l}”标签的连接"),
                },
                lang.text(
                    "Add the label in a connection's properties.",
                    "在连接属性中添加标签。",
                )
                .into(),
            ),
            SidebarFilter::All => (
                lang.text("No connections", "没有连接").into(),
                String::new(),
            ),
        }
    };
    v_flex()
        .flex_1()
        .items_center()
        .justify_center()
        .gap_3()
        .child(logo_mark(cx))
        .child(div().text_lg().font_semibold().child(title))
        .when(!hint.is_empty(), |this| {
            this.child(div().text_color(theme::muted(cx)).child(hint))
        })
        .when(query.trim().is_empty(), |this| {
            this.child(
                Button::new("empty-new")
                    .primary()
                    .label(lang.text("New connection", "新建连接"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.on_new(&NewConnection, window, cx);
                    })),
            )
        })
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the `gpui::*` glob would shadow `#[test]`.
    use super::{Language, parse_labels, relative_time, unix_now};

    #[test]
    fn labels_are_trimmed_sorted_and_deduped() {
        assert_eq!(
            parse_labels(" work, lab ,,work, home "),
            vec!["home", "lab", "work"]
        );
        assert!(parse_labels("  ").is_empty());
    }

    #[test]
    fn relative_time_buckets() {
        let now = unix_now();
        assert_eq!(relative_time(now, Language::English), "just now");
        assert_eq!(relative_time(now - 120, Language::English), "2 min ago");
        assert_eq!(relative_time(now - 7200, Language::English), "2 h ago");
        assert_eq!(
            relative_time(now - 3 * 86_400, Language::English),
            "3 d ago"
        );
    }
}

#[cfg(test)]
mod ui_tests;
