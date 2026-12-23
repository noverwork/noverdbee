//! Add or edit a saved database connection, and test it before saving.

use std::time::Instant;

use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::select::{Select, SelectEvent};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use shared::{DbConnectionRecord, Environment, McpAccess};

use crate::db::tunnel::{TUNNEL_KUBERNETES, TUNNEL_SSH};
use crate::db::{
    Session, SessionManager, DRIVER_POSTGRES, DRIVER_QDRANT, DRIVER_REDIS, DRIVER_SQLITE,
};
use crate::ui::bridge::backend;
use crate::ui::i18n::{t, tf};
use crate::ui::store::{store, Store};
use crate::ui::theme;
use crate::ui::views::common::{self, Choice, ChoiceSelect};

const DEFAULT_PORT: i32 = 5432;

/// The port a server of this driver listens on unless told otherwise.
fn default_port(driver: &str) -> i32 {
    match driver {
        DRIVER_REDIS => 6379,
        DRIVER_QDRANT => 6333,
        _ => DEFAULT_PORT,
    }
}

/// What the user and database fields suggest while they are empty.
fn hints(driver: &str) -> (&'static str, &'static str) {
    match driver {
        DRIVER_REDIS => ("default", "0"),
        _ => ("postgres", "postgres"),
    }
}

#[derive(Debug, Default, PartialEq)]
struct Errors {
    name: Option<&'static str>,
    path: Option<&'static str>,
    host: Option<&'static str>,
    port: Option<&'static str>,
    database: Option<&'static str>,
    username: Option<&'static str>,
    ssh_host: Option<&'static str>,
    kubeconfig: Option<&'static str>,
    kube_resource: Option<&'static str>,
}

/// Checks what the record's driver and tunnel need. `port` is the text as
/// typed.
fn validate(record: &DbConnectionRecord, port: &str) -> Errors {
    let missing = |value: &str, message: &'static str| value.trim().is_empty().then_some(message);
    let sqlite = record.driver == DRIVER_SQLITE;
    let postgres = record.driver == DRIVER_POSTGRES;
    let redis = record.driver == DRIVER_REDIS;
    let ssh = record.tunnel == TUNNEL_SSH;
    let kubernetes = record.tunnel == TUNNEL_KUBERNETES;
    let port_error = |port: &str| {
        (!matches!(port.trim().parse::<u16>(), Ok(1..)))
            .then_some("Port must be a number from 1 to 65535")
    };
    Errors {
        ssh_host: (ssh && record.ssh_host_id.is_none()).then_some("Choose an SSH host"),
        kubeconfig: (kubernetes && record.kubeconfig_id.is_none()).then_some("Choose a kubeconfig"),
        kube_resource: kubernetes
            .then(|| missing(&record.kube_resource, "Resource is required"))
            .flatten(),
        name: missing(&record.name, "Name is required"),
        path: sqlite
            .then(|| missing(&record.path, "Choose a database file"))
            .flatten(),
        // A Kubernetes tunnel reaches the pod by its resource, not a host.
        host: (!sqlite && !kubernetes)
            .then(|| missing(&record.host, "Host is required"))
            .flatten(),
        port: (!sqlite).then(|| port_error(port)).flatten(),
        // Redis numbers its databases; the field may stay empty for 0.
        database: (redis
            && !record.database.trim().is_empty()
            && record.database.trim().parse::<u32>().is_err())
        .then_some("Database number must be a number"),
        username: postgres
            .then(|| missing(&record.username, "User is required"))
            .flatten(),
    }
}

enum Test {
    Idle,
    Running,
    Passed(SharedString),
    Failed(SharedString),
}

pub struct DbConnectionForm {
    store: Entity<Store>,
    /// The connection being edited; `None` adds a new one.
    id: Option<String>,
    driver: Entity<ChoiceSelect>,
    name: Entity<InputState>,
    group: Entity<InputState>,
    environment: Entity<ChoiceSelect>,
    path: Entity<InputState>,
    read_only: bool,
    mcp: McpAccess,
    host: Entity<InputState>,
    port: Entity<InputState>,
    database: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    ssl_mode: Entity<ChoiceSelect>,
    /// Redis and Qdrant: whether to speak TLS.
    tls: bool,
    tunnel: Entity<ChoiceSelect>,
    ssh_host: Entity<ChoiceSelect>,
    kubeconfig: Entity<ChoiceSelect>,
    kube_context: Entity<InputState>,
    kube_namespace: Entity<InputState>,
    kube_resource: Entity<InputState>,
    errors: Errors,
    error: Option<SharedString>,
    saving: bool,
    test: Test,
    _subscriptions: Vec<Subscription>,
}

impl DbConnectionForm {
    /// Edits connection `id`, or adds one, in `group` when given.
    pub fn new(
        id: Option<String>,
        group: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = store(cx);
        let (existing, group_name) = {
            let store = store.read(cx);
            let existing = id.as_deref().and_then(|id| store.connection(id)).cloned();
            let group_name = existing
                .as_ref()
                .and_then(|record| record.group_id.as_deref())
                .and_then(|group_id| store.groups.iter().find(|group| group.id == group_id))
                .map(|group| group.name.clone())
                .or(group)
                .unwrap_or_default();
            let new = DbConnectionRecord {
                driver: DRIVER_SQLITE.to_string(),
                port: DEFAULT_PORT,
                ssl_mode: "prefer".to_string(),
                ..DbConnectionRecord::default()
            };
            (existing.unwrap_or(new), group_name)
        };
        let (hosts, kubeconfigs) = {
            let store = store.read(cx);
            (
                store
                    .ssh_hosts
                    .iter()
                    .map(|host| Choice::new(host.id.clone(), host.name.clone()))
                    .collect(),
                store
                    .kubeconfigs
                    .iter()
                    .map(|kubeconfig| Choice::new(kubeconfig.id.clone(), kubeconfig.name.clone()))
                    .collect(),
            )
        };
        let ssh_host = common::new_select(
            hosts,
            existing.ssh_host_id.as_deref().unwrap_or_default(),
            window,
            cx,
        );
        let kubeconfig = common::new_select(
            kubeconfigs,
            existing.kubeconfig_id.as_deref().unwrap_or_default(),
            window,
            cx,
        );
        let driver = common::new_select(
            vec![
                Choice::new(DRIVER_SQLITE, "SQLite"),
                Choice::new(DRIVER_POSTGRES, "PostgreSQL"),
                Choice::new(DRIVER_REDIS, "Redis"),
                Choice::new(DRIVER_QDRANT, "Qdrant"),
            ],
            &existing.driver,
            window,
            cx,
        );
        let ssl_mode = common::new_select(
            ["disable", "prefer", "require"]
                .map(|mode| Choice::new(mode, mode))
                .to_vec(),
            if existing.ssl_mode.is_empty() {
                "prefer"
            } else {
                &existing.ssl_mode
            },
            window,
            cx,
        );
        let environment = common::new_select(
            Environment::ALL
                .map(|environment| {
                    Choice::new(environment.as_str(), environment_label(environment))
                })
                .to_vec(),
            existing.environment.as_str(),
            window,
            cx,
        );
        let tunnel = common::new_select(
            vec![
                Choice::new("", t("None")),
                Choice::new(TUNNEL_SSH, "SSH"),
                Choice::new(TUNNEL_KUBERNETES, "Kubernetes"),
            ],
            &existing.tunnel,
            window,
            cx,
        );
        // Switching driver or tunnel swaps the sections and clears their
        // messages.
        let reset = |this: &mut Self, _, _: &SelectEvent<Vec<Choice>>, cx: &mut Context<Self>| {
            this.errors = Errors::default();
            this.test = Test::Idle;
            cx.notify();
        };
        let _subscriptions = vec![
            cx.subscribe_in(
                &driver,
                window,
                |this, _, event: &SelectEvent<Vec<Choice>>, window, cx| {
                    this.errors = Errors::default();
                    this.test = Test::Idle;
                    // A port nobody typed follows the driver.
                    if let SelectEvent::Confirm(Some(driver)) = event {
                        let (user, database) = hints(driver);
                        this.username
                            .update(cx, |input, cx| input.set_placeholder(user, window, cx));
                        this.database
                            .update(cx, |input, cx| input.set_placeholder(database, window, cx));
                        let typed = this.port.read(cx).value().to_string();
                        let untouched = [DRIVER_POSTGRES, DRIVER_REDIS, DRIVER_QDRANT]
                            .into_iter()
                            .any(|driver| typed == default_port(driver).to_string());
                        if untouched {
                            let port = default_port(driver).to_string();
                            this.port
                                .update(cx, |input, cx| input.set_value(port, window, cx));
                        }
                    }
                    cx.notify();
                },
            ),
            cx.subscribe(&tunnel, reset),
        ];
        let mut input = |value: String, placeholder: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value)
                    .placeholder(placeholder)
            })
        };
        let port = if existing.port > 0 {
            existing.port
        } else {
            DEFAULT_PORT
        };
        let (user_hint, database_hint) = hints(&existing.driver);
        Self {
            name: input(existing.name, "orders"),
            group: input(group_name, "analytics"),
            environment,
            path: input(existing.path, "/path/to/database.db"),
            host: input(existing.host, "localhost"),
            port: input(port.to_string(), "5432"),
            database: input(existing.database, database_hint),
            username: input(existing.username, user_hint),
            kube_context: input(existing.kube_context, "current-context"),
            kube_namespace: input(existing.kube_namespace, "default"),
            kube_resource: input(existing.kube_resource, "svc/postgres"),
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .default_value(existing.password)
            }),
            ssh_host,
            kubeconfig,
            tunnel,
            read_only: existing.read_only,
            mcp: existing.mcp,
            driver,
            ssl_mode,
            tls: existing.ssl_mode == "require",
            store,
            id,
            errors: Errors::default(),
            error: None,
            saving: false,
            test: Test::Idle,
            _subscriptions,
        }
    }

    fn driver(&self, cx: &App) -> String {
        common::selected(&self.driver, cx).unwrap_or_else(|| DRIVER_SQLITE.to_string())
    }

    /// The record the fields describe, with what its tunnel signs in with
    /// filled in; fields of the other driver stay empty.
    fn record(&self, cx: &App) -> DbConnectionRecord {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let shared = DbConnectionRecord {
            id: self.id.clone().unwrap_or_default(),
            name: text(&self.name),
            environment: Environment::parse(
                &common::selected(&self.environment, cx).unwrap_or_default(),
            ),
            mcp: self.mcp,
            read_only: self.read_only,
            ..DbConnectionRecord::default()
        };
        let driver = self.driver(cx);
        if driver != DRIVER_SQLITE {
            let tunnel = common::selected(&self.tunnel, cx).unwrap_or_default();
            let ssh = tunnel == TUNNEL_SSH;
            let kubernetes = tunnel == TUNNEL_KUBERNETES;
            let when =
                |on: bool, input: &Entity<InputState>| if on { text(input) } else { String::new() };
            let postgres = driver == DRIVER_POSTGRES;
            let mut record = DbConnectionRecord {
                driver: driver.clone(),
                ssh_host_id: ssh.then(|| common::selected(&self.ssh_host, cx)).flatten(),
                kubeconfig_id: kubernetes
                    .then(|| common::selected(&self.kubeconfig, cx))
                    .flatten(),
                kube_context: when(kubernetes, &self.kube_context),
                kube_namespace: when(kubernetes, &self.kube_namespace),
                kube_resource: when(kubernetes, &self.kube_resource),
                tunnel,
                host: when(!kubernetes, &self.host),
                port: text(&self.port).parse().unwrap_or(0),
                database: when(driver != DRIVER_QDRANT, &self.database),
                username: when(driver != DRIVER_QDRANT, &self.username),
                // A password may begin or end with a space. Qdrant's API key goes here.
                password: self.password.read(cx).value().to_string(),
                ssl_mode: if postgres {
                    common::selected(&self.ssl_mode, cx).unwrap_or_default()
                } else if self.tls {
                    "require".to_string()
                } else {
                    "disable".to_string()
                },
                ..shared
            };
            let store = self.store.read(cx);
            record.resolve(&store.ssh_hosts, &store.ssh_keys, &store.kubeconfigs);
            record
        } else {
            DbConnectionRecord {
                driver: DRIVER_SQLITE.to_string(),
                path: text(&self.path),
                ..shared
            }
        }
    }

    /// Checks the fields; `false` when the form cannot be used yet.
    fn check(&mut self, cx: &mut Context<Self>) -> bool {
        self.errors = validate(&self.record(cx), &self.port.read(cx).value());
        cx.notify();
        self.errors == Errors::default()
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| store.close_form(cx));
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.pop() else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let path = path.to_string_lossy().into_owned();
                this.path
                    .update(cx, |input, cx| input.set_value(path, window, cx));
                this.test = Test::Idle;
                cx.notify();
            });
        })
        .detach();
    }

    fn run_test(&mut self, cx: &mut Context<Self>) {
        if matches!(self.test, Test::Running) || !self.check(cx) {
            return;
        }
        let record = self.record(cx);
        self.test = Test::Running;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let tested =
                backend(async move { Session::open(&record).await?.version().await }).await;
            let elapsed = started.elapsed().as_millis().to_string();
            let _ = this.update(cx, |this, cx| {
                this.test = match tested {
                    Ok(version) => Test::Passed(tf(
                        "Connected · {version} · {elapsed} ms",
                        &[("version", &version), ("elapsed", &elapsed)],
                    )),
                    Err(error) => Test::Failed(error.into()),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving || !self.check(cx) {
            return;
        }
        self.saving = true;
        self.error = None;
        cx.notify();
        let record = self.record(cx);
        let group = self.group.read(cx).value().to_string();
        let app = self.store.read(cx).app();
        cx.spawn(async move |this, cx| {
            let saved = backend(async move {
                let saved =
                    crate::store::connections::connection_save(record, group, app.state()).await?;
                // An open session still uses the old settings.
                app.state::<SessionManager>().disconnect(&saved.id);
                Ok::<_, String>(())
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                match saved {
                    Ok(()) => {
                        this.store.update(cx, |store, cx| store.refresh(cx));
                        this.close(cx);
                    }
                    Err(error) => this.error = Some(error.into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_test(&self) -> Option<Div> {
        let (text, failed) = match &self.test {
            Test::Idle | Test::Running => return None,
            Test::Passed(text) => (text.clone(), false),
            Test::Failed(text) => (text.clone(), true),
        };
        let panel = div()
            .px_4()
            .py_3()
            .rounded(theme::RADIUS)
            .border_1()
            .text_sm();
        Some(if failed {
            panel
                .border_color(theme::SEAL.opacity(0.6))
                .text_color(theme::RED_TEXT)
                .child(text)
        } else {
            panel
                .border_color(theme::hairline())
                .text_color(theme::STENCIL_DIM)
                .child(text)
        })
    }

    fn render_file(&self, cx: &Context<Self>) -> Div {
        common::field(
            t("Path"),
            h_flex()
                .gap_2()
                .child(div().flex_1().min_w_0().child(Input::new(&self.path)))
                .child(
                    Button::new("browse")
                        .outline()
                        .label(t("Browse"))
                        .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
                ),
            self.errors.path.map(t),
        )
    }

    /// The group field, with the existing groups to pick from so a typo does
    /// not start a second group.
    fn render_group(&self, cx: &Context<Self>) -> Div {
        let groups = &self.store.read(cx).groups;
        v_flex()
            .gap_2()
            .child(Input::new(&self.group))
            .when(!groups.is_empty(), |field| {
                field.child(
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .children(groups.iter().map(|group| {
                            let name = group.name.clone();
                            Button::new(SharedString::from(format!("group-{}", group.id)))
                                .outline()
                                .xsmall()
                                .label(group.name.clone())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let name = name.clone();
                                    this.group
                                        .update(cx, |input, cx| input.set_value(name, window, cx));
                                }))
                        })),
                )
            })
    }

    fn render_server(&self, cx: &Context<Self>) -> Div {
        let driver = self.driver(cx);
        let kubernetes = common::selected(&self.tunnel, cx).as_deref() == Some(TUNNEL_KUBERNETES);
        let address = if kubernetes {
            // The tunnel's resource names the pod; only the port is needed.
            common::field(
                t("Service or container port"),
                Input::new(&self.port),
                self.errors.port.map(t),
            )
        } else {
            h_flex()
                .items_start()
                .gap_3()
                .child(div().flex_1().min_w_0().child(common::field(
                    t("Host"),
                    Input::new(&self.host),
                    self.errors.host.map(t),
                )))
                .child(div().w_32().child(common::field(
                    t("Port"),
                    Input::new(&self.port),
                    self.errors.port.map(t),
                )))
        };
        let tls = common::field(
            t("TLS"),
            Switch::new("tls").checked(self.tls).on_change(cx.listener(
                |this, checked: &bool, _, cx| {
                    this.tls = *checked;
                    cx.notify();
                },
            )),
            None,
        );
        let section = common::form_section(t("Server"), None).child(address);
        match driver.as_str() {
            DRIVER_QDRANT => section.child(common::field_pair(
                common::field(t("API key"), Input::new(&self.password).mask_toggle(), None),
                tls,
            )),
            DRIVER_REDIS => section
                .child(common::field_pair(
                    common::field(t("User"), Input::new(&self.username), None),
                    common::field(
                        t("Password"),
                        Input::new(&self.password).mask_toggle(),
                        None,
                    ),
                ))
                .child(common::field_pair(
                    common::field(
                        t("Database number"),
                        Input::new(&self.database),
                        self.errors.database.map(t),
                    ),
                    tls,
                )),
            _ => section
                .child(common::field_pair(
                    common::field(
                        t("User"),
                        Input::new(&self.username),
                        self.errors.username.map(t),
                    ),
                    common::field(
                        t("Password"),
                        Input::new(&self.password).mask_toggle(),
                        None,
                    ),
                ))
                .child(common::field_pair(
                    common::field(t("Database"), Input::new(&self.database), None),
                    common::field(t("SSL mode"), Select::new(&self.ssl_mode), None),
                )),
        }
    }
}

impl DbConnectionForm {
    /// How to reach the server: directly, through SSH, or a Kubernetes pod.
    fn render_tunnel(&self, cx: &App) -> Div {
        let tunnel = common::selected(&self.tunnel, cx).unwrap_or_default();
        let through = common::field(t("Connect through"), Select::new(&self.tunnel), None);
        let section = common::form_section(t("Tunnel"), None);
        // What to pick from, or where to add the first one.
        let pick = |label: SharedString,
                    select: &Entity<ChoiceSelect>,
                    error: Option<&'static str>,
                    none_saved: Option<SharedString>| {
            common::field(label, Select::new(select), error.map(t)).children(
                none_saved.map(|hint| div().text_xs().text_color(theme::STENCIL_MUTE).child(hint)),
            )
        };
        let store = self.store.read(cx);
        // The way through and what it goes through share a row.
        match tunnel.as_str() {
            TUNNEL_SSH => section.child(common::field_pair(
                through,
                pick(
                    t("SSH host"),
                    &self.ssh_host,
                    self.errors.ssh_host,
                    store
                        .ssh_hosts
                        .is_empty()
                        .then(|| t("No SSH hosts saved yet. Add one on the SSH Hosts page.")),
                ),
            )),
            TUNNEL_KUBERNETES => section
                .child(common::field_pair(
                    through,
                    pick(
                        t("Kubeconfig"),
                        &self.kubeconfig,
                        self.errors.kubeconfig,
                        store.kubeconfigs.is_empty().then(|| {
                            t("No kubeconfigs saved yet. Add one on the Kubeconfigs page.")
                        }),
                    ),
                ))
                .child(common::field_pair(
                    common::field(t("Context"), Input::new(&self.kube_context), None),
                    common::field(t("Namespace"), Input::new(&self.kube_namespace), None),
                ))
                .child(common::field(
                    t("Resource"),
                    Input::new(&self.kube_resource),
                    self.errors.kube_resource.map(t),
                )),
            _ => section.child(common::field_pair(through, div())),
        }
    }

    /// Which MCP tools AI clients may use here; all off keeps it out of MCP.
    fn render_mcp(&self, cx: &Context<Self>) -> Div {
        type Flag = fn(&mut McpAccess) -> &mut bool;
        let tools: [(&'static str, Flag); 4] = [
            ("select", |access| &mut access.select),
            ("insert", |access| &mut access.insert),
            ("update", |access| &mut access.update),
            ("delete", |access| &mut access.delete),
        ];
        let mut mcp = self.mcp;
        let read_only = self.read_only;
        common::form_section(
            t("MCP"),
            Some(t("All off hides this connection from AI clients.")),
        )
        .child(h_flex().gap_6().children(tools.map(|(name, flag)| {
            Checkbox::new(SharedString::from(format!("mcp-{name}")))
                .label(name)
                .checked(*flag(&mut mcp) && (name == "select" || !read_only))
                .disabled(name != "select" && read_only)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    *flag(&mut this.mcp) = *checked;
                    cx.notify();
                }))
        })))
    }
}

fn environment_label(environment: Environment) -> SharedString {
    match environment {
        Environment::Local => t("Local"),
        Environment::Development => t("Development"),
        Environment::Staging => t("Staging"),
        Environment::Production => t("Production"),
    }
}

impl Render for DbConnectionForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let driver = self.driver(cx);
        let sqlite = driver == DRIVER_SQLITE;
        let connection = common::form_section(None, None)
            .child(common::field_pair(
                common::field(t("Database type"), Select::new(&self.driver), None),
                common::field(t("Environment"), Select::new(&self.environment), None),
            ))
            .child(common::field_pair(
                common::field(t("Name"), Input::new(&self.name), self.errors.name.map(t)),
                common::field(t("Group"), self.render_group(cx), None),
            ))
            .when(sqlite, |section| section.child(self.render_file(cx)))
            .child(
                Switch::new("read-only")
                    .checked(self.read_only)
                    .label(t("Read-only"))
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.read_only = *checked;
                        cx.notify();
                    })),
            );
        let testing = matches!(self.test, Test::Running);

        common::form_page(
            self.error.clone(),
            v_flex()
                .gap_4()
                .child(connection)
                // The tunnel decides which address fields the server asks for.
                .when(!sqlite, |form| {
                    form.child(self.render_tunnel(cx))
                        .child(self.render_server(cx))
                })
                .child(self.render_mcp(cx))
                .children(self.render_test()),
            h_flex()
                .w_full()
                .justify_between()
                .child(
                    Button::new("test-connection")
                        .outline()
                        .label(t("Test connection"))
                        .loading(testing)
                        .disabled(testing)
                        .on_click(cx.listener(|this, _, _, cx| this.run_test(cx))),
                )
                .child(common::form_buttons(
                    t("Save"),
                    self.saving,
                    cx.listener(|this, _, _, cx| this.close(cx)),
                    cx.listener(|this, _, _, cx| this.save(cx)),
                )),
        )
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: that would pull in GPUI's own `test` attribute.
    use super::{validate, Errors};
    use crate::db::tunnel::{TUNNEL_KUBERNETES, TUNNEL_SSH};
    use crate::db::{DRIVER_POSTGRES, DRIVER_QDRANT, DRIVER_REDIS, DRIVER_SQLITE};
    use shared::DbConnectionRecord;

    #[test]
    fn redis_and_qdrant_need_a_server_but_no_user() {
        let record = |driver: &str, database: &str| DbConnectionRecord {
            name: "cache".to_string(),
            driver: driver.to_string(),
            host: "localhost".to_string(),
            database: database.to_string(),
            ..Default::default()
        };
        for database in ["", " 3 "] {
            assert_eq!(
                validate(&record(DRIVER_REDIS, database), "6379"),
                Errors::default()
            );
        }
        assert_eq!(
            validate(&record(DRIVER_QDRANT, ""), "6333"),
            Errors::default()
        );
        assert_eq!(
            validate(&record(DRIVER_REDIS, "main"), "0"),
            Errors {
                database: Some("Database number must be a number"),
                port: Some("Port must be a number from 1 to 65535"),
                ..Errors::default()
            }
        );
    }

    #[test]
    fn each_driver_asks_only_for_its_own_fields() {
        let sqlite = DbConnectionRecord {
            name: "orders".to_string(),
            driver: DRIVER_SQLITE.to_string(),
            path: "/tmp/a.db".to_string(),
            ..Default::default()
        };
        assert_eq!(validate(&sqlite, ""), Errors::default());
        let blank = DbConnectionRecord {
            driver: DRIVER_SQLITE.to_string(),
            ..Default::default()
        };
        assert_eq!(
            validate(&blank, "5432"),
            Errors {
                name: Some("Name is required"),
                path: Some("Choose a database file"),
                ..Errors::default()
            }
        );

        let postgres = DbConnectionRecord {
            name: "orders".to_string(),
            driver: DRIVER_POSTGRES.to_string(),
            host: "db.internal".to_string(),
            username: "app".to_string(),
            ..Default::default()
        };
        assert_eq!(validate(&postgres, "5432"), Errors::default());
        let incomplete = DbConnectionRecord {
            host: " ".to_string(),
            username: String::new(),
            ..postgres
        };
        for port in ["", "0", "70000", "abc"] {
            assert_eq!(
                validate(&incomplete, port),
                Errors {
                    host: Some("Host is required"),
                    port: Some("Port must be a number from 1 to 65535"),
                    username: Some("User is required"),
                    ..Errors::default()
                },
                "port {port:?}"
            );
        }
    }

    #[test]
    fn each_tunnel_asks_only_for_its_own_fields() {
        let postgres = DbConnectionRecord {
            name: "orders".to_string(),
            driver: DRIVER_POSTGRES.to_string(),
            host: "db.internal".to_string(),
            username: "app".to_string(),
            ..Default::default()
        };
        let ssh = DbConnectionRecord {
            tunnel: TUNNEL_SSH.to_string(),
            ..postgres.clone()
        };
        assert_eq!(
            validate(&ssh, "5432"),
            Errors {
                ssh_host: Some("Choose an SSH host"),
                ..Errors::default()
            }
        );
        let ssh = DbConnectionRecord {
            ssh_host_id: Some("bastion".to_string()),
            ..ssh
        };
        assert_eq!(validate(&ssh, "5432"), Errors::default());

        let kubernetes = DbConnectionRecord {
            host: String::new(),
            tunnel: TUNNEL_KUBERNETES.to_string(),
            ..postgres
        };
        assert_eq!(
            validate(&kubernetes, "5432"),
            Errors {
                kube_resource: Some("Resource is required"),
                kubeconfig: Some("Choose a kubeconfig"),
                ..Errors::default()
            }
        );
    }
}
