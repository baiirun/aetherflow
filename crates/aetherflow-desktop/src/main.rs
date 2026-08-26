mod composer;
mod daemon;
mod preferences;
mod transcript;

use aetherflow_pi::{
    AetherflowClient, AetherflowClientOptions, AssistantMessageEvent, CreateSessionOptions,
    DEFAULT_SESSION_DIRECTORY_KEY, DEFAULT_SESSION_EVENT_PAGE_SIZE, DEFAULT_WORKSPACE_CATALOG_KEY,
    PiEvent, RpcResponse, SESSION_DIRECTORY_ACTOR_NAME, SessionDescriptor, SessionEvent,
    SessionEventPayload, WORKSPACE_CATALOG_ACTOR_NAME, discover_skill_commands,
    new_session_command_id,
};
use aetherflow_storage::{DirectoryId, SessionId, Workspace, WorkspaceId};
use composer::{ComposerCompletionProvider, ComposerSuggestion, index_workspace_files};
use daemon::{DaemonTarget, ManagedDaemon};
use gpui::{
    Animation, AnimationExt as _, App, Application, AssetSource, Bounds, Context, Div, Entity,
    ExternalPaths, HighlightStyle, Hsla, KeyBinding, MouseButton, ObjectFit, PathBuilder,
    PathPromptOptions, Pixels, ScrollHandle, SharedString, StyledImage as _, StyledText,
    Subscription, Timer, TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds,
    WindowOptions, canvas, div, ease_out_quint, img, point, prelude::*, px, relative, rgb, rgba,
    size,
};
use gpui_component::input::{self, Input, InputEvent, InputState};
use gpui_component::resizable::{h_resizable, resizable_panel};
use gpui_component::text::{TextView, TextViewStyle};
use gpui_component::{Icon, IconName};
use preferences::DesktopPreferences;
use std::{
    borrow::Cow,
    cmp::Reverse,
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    io::Cursor,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;
use tokio::time::sleep;
use transcript::{
    ConversationImage, ConversationItem, ConversationMessage, ConversationRole, ToolCallView,
    ToolGroup, ToolStatus, apply_conversation_event, completed_user_message,
    conversation_from_events,
};

const SIDEBAR_WIDTH: f32 = 280.;
const SIDEBAR_MIN_WIDTH: f32 = 220.;
const SIDEBAR_MAX_WIDTH: f32 = 420.;
const CHAT_FONT_SIZE: f32 = 14.;
const SESSION_ROW_HEIGHT: f32 = 30.;
const SESSION_ROW_ACTION_HEIGHT: f32 = 22.;
const SESSION_ROW_ACTION_TOP: f32 = (SESSION_ROW_HEIGHT - SESSION_ROW_ACTION_HEIGHT) / 2.;
const SESSION_WORKING_INDICATOR_DURATION: Duration = Duration::from_millis(900);
const WORKSPACE_FOLDER_ANIMATION_DURATION: Duration = Duration::from_millis(160);
const BOTTOM_FOLLOW_THRESHOLD: f32 = 32.;
const CONTENT_SHIFT_TIME_CONSTANT: Duration = Duration::from_millis(55);
const CONTENT_SHIFT_SETTLE_DISTANCE: f32 = 0.5;
const CONVERSATION_EVENT_PAGE_SIZE: u32 = DEFAULT_SESSION_EVENT_PAGE_SIZE;
const SESSION_FOLLOW_RECONNECT_ATTEMPTS: u32 = 5;
const SESSION_FOLLOW_RECONNECT_INITIAL_DELAY: Duration = Duration::from_millis(100);
const TOOL_GROUP_SHIMMER_DURATION: Duration = Duration::from_millis(1_600);
const TOOL_GROUP_SHIMMER_BAND_WIDTH: f32 = 0.24;
const AGENT_BLOB_SIZE: f32 = 32.;
const AGENT_BLOB_LOOP_DURATION: Duration = Duration::from_secs(600);
const AGENT_BLOB_TRANSITION_DURATION: Duration = Duration::from_millis(240);
const MAX_PENDING_IMAGES: usize = 4;
const MAX_IMAGE_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_PROCESSED_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES: usize = 6 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 2_000;
const MAX_VISIBLE_COMPOSER_COMPLETIONS: usize = 7;

struct DesktopAssets;

impl AssetSource for DesktopAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        let bytes: Option<&'static [u8]> = match path {
            "icons/plus.svg" => Some(include_bytes!("../assets/icons/plus.svg")),
            "icons/close.svg" => Some(include_bytes!("../assets/icons/close.svg")),
            "icons/folder.svg" => Some(include_bytes!("../assets/icons/folder.svg")),
            "icons/folder-closed.svg" => Some(include_bytes!("../assets/icons/folder-closed.svg")),
            "icons/folder-open.svg" => Some(include_bytes!("../assets/icons/folder-open.svg")),
            _ => None,
        };
        Ok(bytes.map(Cow::Borrowed))
    }

    fn list(&self, _path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

gpui::actions!(aetherflow, [ArchiveActiveSession, NewSession, Quit]);

#[derive(Default)]
struct BottomFollowAnimation {
    measured_max_offset: Option<Pixels>,
    content_offset_y: Pixels,
    last_frame_at: Option<Instant>,
    frame_scheduled: bool,
}

enum SessionLoadState {
    Loading,
    Loaded,
    Failed(String),
}

enum PromptUpdate {
    Created {
        session_id: SessionId,
        command_id: String,
    },
    PromptDispatchFinished {
        session_id: SessionId,
        error: Option<String>,
    },
    SteeringFinished {
        session_id: SessionId,
        error: Option<String>,
    },
    Failed {
        session_id: Option<SessionId>,
        error: String,
    },
}

enum SessionFollowerUpdate {
    Loaded {
        session_id: SessionId,
        generation: u64,
        events: Vec<SessionEvent>,
        attachment_warnings: Vec<String>,
    },
    Event {
        generation: u64,
        event: SessionEvent,
        attachment_warning: Option<String>,
    },
    Failed {
        session_id: SessionId,
        generation: u64,
        error: String,
    },
}

struct SessionFollowerHandle {
    generation: u64,
    cancel: oneshot::Sender<()>,
    cursor: Arc<AtomicU64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingUserMessage {
    after_sequence: u64,
    message: ConversationMessage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmissionKind {
    NewSession {
        workspace_id: WorkspaceId,
        directory_id: DirectoryId,
    },
    Prompt(SessionId),
    Steer(SessionId),
}

impl SubmissionKind {
    fn session_id(self) -> Option<SessionId> {
        match self {
            Self::NewSession { .. } => None,
            Self::Prompt(session_id) | Self::Steer(session_id) => Some(session_id),
        }
    }
}

/// Tracks only local command dispatch. Durable Pi events own transcript and
/// agent-turn lifecycle state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SessionRequestState {
    #[default]
    Idle,
    Submitting,
    Steering,
    Cancelling,
}

impl SessionRequestState {
    fn transition(&mut self, from: Self, to: Self) -> bool {
        if *self != from {
            return false;
        }
        *self = to;
        true
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SessionTurnPhase {
    /// Replay has not yet observed a lifecycle event, so local dispatch state
    /// cannot safely be interpreted as idle or settled.
    #[default]
    Unknown,
    /// An `agent_start` has occurred without a later settlement boundary.
    Active,
    /// Pi emitted `agent_settled`, or the Session terminated.
    Settled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionSidebarIndicator {
    None,
    Working,
    Attention,
}

/// Reconstructed exclusively from replayed and live Session Events.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SessionRuntimeState {
    turn_phase: SessionTurnPhase,
    steering_queue: Vec<String>,
    follow_up_queue: Vec<String>,
}

impl SessionRuntimeState {
    fn has_active_turn(&self) -> bool {
        self.turn_phase == SessionTurnPhase::Active
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentBlobState {
    Idle,
    Thinking,
    Working,
    Responding,
    Error,
}

#[derive(Clone, Copy, Debug)]
struct AgentBlobTransition {
    from: AgentBlobState,
    to: AgentBlobState,
    started_at: Instant,
}

#[derive(Clone, Copy, Debug)]
struct AgentTurnPresentation {
    session_id: SessionId,
    blob_transition: AgentBlobTransition,
    elapsed: Option<Duration>,
}

impl AgentBlobTransition {
    fn idle() -> Self {
        Self {
            from: AgentBlobState::Idle,
            to: AgentBlobState::Idle,
            started_at: Instant::now(),
        }
    }
}

enum DaemonStartup {
    Existing(DesktopData),
    Launched {
        daemon: ManagedDaemon,
        data: DesktopData,
    },
}

struct DesktopData {
    sessions: Vec<SessionDescriptor>,
    workspaces: Vec<Workspace>,
}

#[derive(Clone)]
struct PendingImage {
    id: u64,
    path: PathBuf,
    image: ConversationImage,
}

async fn load_sessions_after_daemon_ready(
    client: &AetherflowClient,
    target: &DaemonTarget,
) -> Result<DesktopData, String> {
    daemon::recover_stalled_actor(
        target,
        SESSION_DIRECTORY_ACTOR_NAME,
        DEFAULT_SESSION_DIRECTORY_KEY,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    daemon::recover_stalled_actor(
        target,
        WORKSPACE_CATALOG_ACTOR_NAME,
        DEFAULT_WORKSPACE_CATALOG_KEY,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    let (sessions, workspaces) = tokio::try_join!(client.list_sessions(), client.list_workspaces())
        .map_err(|error| format!("{error:#}"))?;
    Ok(DesktopData {
        sessions,
        workspaces,
    })
}

struct DesktopShell {
    runtime: Arc<Runtime>,
    client: AetherflowClient,
    daemon_target: DaemonTarget,
    managed_daemon: Option<ManagedDaemon>,
    sessions: Vec<SessionDescriptor>,
    workspaces: Vec<Workspace>,
    selected_session_id: Option<SessionId>,
    selected_workspace_id: Option<WorkspaceId>,
    creating_directory_id: Option<DirectoryId>,
    creating_new_session: bool,
    conversations: HashMap<SessionId, Vec<ConversationItem>>,
    conversation_scrolls: HashMap<SessionId, ScrollHandle>,
    bottom_follow_animations: HashMap<SessionId, BottomFollowAnimation>,
    previous_stream_texts: HashMap<SessionId, String>,
    tool_group_expansion: HashMap<String, bool>,
    expanded_tool_calls: HashSet<String>,
    archived_sessions_collapsed: bool,
    collapsed_workspace_ids: HashSet<WorkspaceId>,
    workspace_disclosure_transition_versions: HashMap<WorkspaceId, u64>,
    loading_conversations: HashSet<SessionId>,
    conversation_errors: HashMap<SessionId, String>,
    conversation_warnings: HashMap<SessionId, String>,
    new_session_messages: Vec<ConversationItem>,
    composer: Entity<InputState>,
    composer_completion: Rc<ComposerCompletionProvider>,
    composer_suggestions: Vec<ComposerSuggestion>,
    selected_composer_suggestion: usize,
    composer_suggestion_request: u64,
    pi_executable: PathBuf,
    pi_runtime_path: Option<OsString>,
    workspace_name: Entity<InputState>,
    workspace_modal_open: bool,
    workspace_draft_directories: Vec<PathBuf>,
    workspace_modal_error: Option<String>,
    is_selecting_workspace_directories: bool,
    pending_images: Vec<PendingImage>,
    next_pending_image_id: u64,
    session_runtime_states: HashMap<SessionId, SessionRuntimeState>,
    session_request_states: HashMap<SessionId, SessionRequestState>,
    session_request_command_ids: HashMap<SessionId, String>,
    sessions_requiring_attention: HashSet<SessionId>,
    // Outlives dispatch state until a newer matching durable user event or a
    // terminal failure reconciles the optimistic prompt.
    pending_prompt_messages: HashMap<SessionId, PendingUserMessage>,
    session_followers: HashMap<SessionId, SessionFollowerHandle>,
    next_follower_generation: u64,
    active_turn_started_at: HashMap<SessionId, Instant>,
    active_turn_tool_group_keys: HashMap<SessionId, String>,
    agent_blob_transitions: HashMap<SessionId, AgentBlobTransition>,
    creating_turn_started_at: Option<Instant>,
    completed_tool_group_durations: HashMap<String, Duration>,
    working_duration_tick_scheduled: bool,
    new_session_request_state: SessionRequestState,
    is_creating_workspace: bool,
    // Steer acknowledgements leave FIFO presentation entries intact until the
    // matching durable message arrives; dispatch failure removes the newest.
    pending_steering_messages: HashMap<SessionId, VecDeque<PendingUserMessage>>,
    load_state: SessionLoadState,
    action_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl Drop for DesktopShell {
    fn drop(&mut self) {
        for (_, follower) in self.session_followers.drain() {
            let _ = follower.cancel.send(());
        }
    }
}

impl DesktopShell {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (preferences, preferences_error) = match DesktopPreferences::load() {
            Ok(preferences) => (preferences, None),
            Err(error) => (
                DesktopPreferences::default(),
                Some(format!("Could not load desktop preferences: {error:#}")),
            ),
        };
        let composer_completion = Rc::new(ComposerCompletionProvider::new());
        let pi_runtime_path = daemon::login_shell_runtime_path().ok().flatten();
        let pi_executable = daemon::executable_on_path("pi", pi_runtime_path.as_deref());
        let composer = cx.new(|cx| InputState::new(window, cx).placeholder("Message Aetherflow"));
        let workspace_name = cx.new(|cx| InputState::new(window, cx).placeholder("Workspace name"));
        let input_subscription = cx.subscribe_in(
            &composer,
            window,
            |shell, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => shell.refresh_composer_suggestions(cx),
                InputEvent::PressEnter { .. } => {
                    if !shell.accept_composer_suggestion(window, cx) {
                        shell.submit_prompt(window, cx);
                    }
                }
                InputEvent::Blur => shell.clear_composer_suggestions(cx),
                InputEvent::Focus => shell.refresh_composer_suggestions(cx),
            },
        );
        let workspace_name_subscription = cx.subscribe_in(
            &workspace_name,
            window,
            |shell, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => shell.create_workspace(cx),
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );
        let client_options = desktop_client_options();
        let daemon_target = DaemonTarget {
            endpoint: client_options.endpoint.clone(),
            attachment_endpoint: client_options.attachment_endpoint.clone(),
            token: client_options.token.clone(),
            namespace: client_options.namespace.clone(),
            pool: client_options.pool.clone(),
        };
        let mut shell = Self {
            runtime: Arc::new(Runtime::new().expect("failed to start desktop async runtime")),
            client: AetherflowClient::connect(client_options),
            daemon_target,
            managed_daemon: None,
            sessions: Vec::new(),
            workspaces: Vec::new(),
            selected_session_id: None,
            selected_workspace_id: None,
            creating_directory_id: None,
            creating_new_session: false,
            conversations: HashMap::new(),
            conversation_scrolls: HashMap::new(),
            bottom_follow_animations: HashMap::new(),
            previous_stream_texts: HashMap::new(),
            tool_group_expansion: HashMap::new(),
            expanded_tool_calls: HashSet::new(),
            archived_sessions_collapsed: preferences.archived_sessions_collapsed,
            collapsed_workspace_ids: preferences.collapsed_workspace_ids.into_iter().collect(),
            workspace_disclosure_transition_versions: HashMap::new(),
            loading_conversations: HashSet::new(),
            conversation_errors: HashMap::new(),
            conversation_warnings: HashMap::new(),
            new_session_messages: Vec::new(),
            composer,
            composer_completion,
            composer_suggestions: Vec::new(),
            selected_composer_suggestion: 0,
            composer_suggestion_request: 0,
            pi_executable,
            pi_runtime_path,
            workspace_name,
            workspace_modal_open: false,
            workspace_draft_directories: Vec::new(),
            workspace_modal_error: None,
            is_selecting_workspace_directories: false,
            pending_images: Vec::new(),
            next_pending_image_id: 0,
            session_runtime_states: HashMap::new(),
            session_request_states: HashMap::new(),
            session_request_command_ids: HashMap::new(),
            sessions_requiring_attention: HashSet::new(),
            pending_prompt_messages: HashMap::new(),
            session_followers: HashMap::new(),
            next_follower_generation: 0,
            active_turn_started_at: HashMap::new(),
            active_turn_tool_group_keys: HashMap::new(),
            agent_blob_transitions: HashMap::new(),
            creating_turn_started_at: None,
            completed_tool_group_durations: HashMap::new(),
            working_duration_tick_scheduled: false,
            new_session_request_state: SessionRequestState::Idle,
            is_creating_workspace: false,
            pending_steering_messages: HashMap::new(),
            load_state: SessionLoadState::Loading,
            action_error: preferences_error,
            _subscriptions: vec![input_subscription, workspace_name_subscription],
        };
        shell.connect_daemon(cx);
        shell
    }

    fn toggle_archived_sessions(&mut self, cx: &mut Context<Self>) {
        self.archived_sessions_collapsed = !self.archived_sessions_collapsed;
        self.save_preferences();
        cx.notify();
    }

    fn toggle_workspace(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        if !self.collapsed_workspace_ids.remove(&workspace_id) {
            self.collapsed_workspace_ids.insert(workspace_id);
        }
        let transition_version = self
            .workspace_disclosure_transition_versions
            .entry(workspace_id)
            .or_default();
        *transition_version = transition_version.saturating_add(1);
        self.save_preferences();
        cx.notify();
    }

    fn save_preferences(&mut self) {
        let mut collapsed_workspace_ids = self
            .collapsed_workspace_ids
            .iter()
            .copied()
            .collect::<Vec<_>>();
        collapsed_workspace_ids.sort_by_key(ToString::to_string);
        let preferences = DesktopPreferences {
            archived_sessions_collapsed: self.archived_sessions_collapsed,
            collapsed_workspace_ids,
        };
        if let Err(error) = preferences.save() {
            self.action_error = Some(format!("Could not save desktop preferences: {error:#}"));
        }
    }

    fn connect_daemon(&mut self, cx: &mut Context<Self>) {
        self.load_state = SessionLoadState::Loading;
        let managed_daemon_running = if let Some(daemon) = &mut self.managed_daemon {
            match daemon.is_running() {
                Ok(true) => true,
                Ok(false) => {
                    self.managed_daemon = None;
                    false
                }
                Err(error) => {
                    self.load_state = SessionLoadState::Failed(format!("{error:#}"));
                    cx.notify();
                    return;
                }
            }
        } else {
            false
        };

        let client = self.client.clone();
        let daemon_target = self.daemon_target.clone();
        let request = self.runtime.spawn(async move {
            let runner_snapshot = daemon::runner_snapshot(&daemon_target)
                .await
                .map_err(|error| format!("{error:#}"))?;
            let replaced_incompatible_daemon = daemon::replace_incompatible_daemon(&daemon_target)
                .await
                .map_err(|error| format!("{error:#}"))?;
            if !replaced_incompatible_daemon
                && runner_snapshot.is_ready()
                && daemon::attachment_is_ready(&daemon_target)
                    .await
                    .map_err(|error| format!("{error:#}"))?
            {
                let data = load_sessions_after_daemon_ready(&client, &daemon_target).await?;
                return Ok(DaemonStartup::Existing(data));
            }

            if managed_daemon_running && !replaced_incompatible_daemon {
                daemon::wait_for_runner(&daemon_target)
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                let data = load_sessions_after_daemon_ready(&client, &daemon_target).await?;
                return Ok(DaemonStartup::Existing(data));
            }

            let mut daemon = tokio::task::spawn_blocking(daemon::launch)
                .await
                .map_err(|error| format!("daemon launch task failed: {error}"))?
                .map_err(|error| format!("{error:#}"))?;
            daemon::wait_for_launched_runner(&daemon_target, &mut daemon, runner_snapshot.keys())
                .await
                .map_err(|error| format!("{error:#}"))?;
            let data = load_sessions_after_daemon_ready(&client, &daemon_target).await?;
            Ok(DaemonStartup::Launched { daemon, data })
        });

        cx.spawn(async move |shell, cx| {
            let result = request
                .await
                .map_err(|error| format!("daemon startup task failed: {error}"))
                .and_then(|result| result);
            let _ = shell.update(cx, |shell, cx| match result {
                Ok(startup) => match startup {
                    DaemonStartup::Existing(data) => {
                        shell.replace_data(data);
                        if let Some(session_id) = shell.selected_session_id {
                            shell.load_conversation(session_id, cx);
                        }
                        cx.notify();
                    }
                    DaemonStartup::Launched { daemon, data } => {
                        shell.managed_daemon = Some(daemon);
                        shell.replace_data(data);
                        if let Some(session_id) = shell.selected_session_id {
                            shell.load_conversation(session_id, cx);
                        }
                        cx.notify();
                    }
                },
                Err(error) => {
                    shell.load_state = SessionLoadState::Failed(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn load_sessions(&mut self, cx: &mut Context<Self>) {
        self.load_state = SessionLoadState::Loading;
        let client = self.client.clone();
        let request = self.runtime.spawn(async move {
            let (sessions, workspaces) =
                tokio::try_join!(client.list_sessions(), client.list_workspaces())
                    .map_err(|error| format!("{error:#}"))?;
            Ok::<_, String>(DesktopData {
                sessions,
                workspaces,
            })
        });

        cx.spawn(async move |shell, cx| {
            let result = request
                .await
                .map_err(|error| format!("session request task failed: {error}"))
                .and_then(|result| result);
            let _ = shell.update(cx, |shell, cx| {
                match result {
                    Ok(data) => {
                        shell.replace_data(data);
                        if let Some(session_id) = shell.selected_session_id {
                            shell.load_conversation(session_id, cx);
                        }
                    }
                    Err(error) => shell.load_state = SessionLoadState::Failed(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn replace_sessions(&mut self, sessions: Vec<SessionDescriptor>) {
        self.replace_selected_session(selection_after_refresh(self.selected_session_id, &sessions));
        if sessions.is_empty() {
            self.creating_new_session = true;
        }
        self.sessions = sessions;
        self.load_state = SessionLoadState::Loaded;
    }

    fn replace_data(&mut self, data: DesktopData) {
        self.workspaces = data.workspaces;
        self.replace_sessions(data.sessions);
        if self.selected_workspace_id.is_none() {
            self.selected_workspace_id = self
                .selected_session()
                .map(session_workspace_id)
                .or_else(|| self.workspaces.first().map(|workspace| workspace.id));
        }
    }

    fn selected_session(&self) -> Option<&SessionDescriptor> {
        let selected = self.selected_session_id?;
        self.sessions.iter().find(|session| session.id == selected)
    }

    fn session_runtime_state(&self, session_id: SessionId) -> SessionRuntimeState {
        self.session_runtime_states
            .get(&session_id)
            .cloned()
            .unwrap_or_default()
    }

    fn session_request_state(&self, session_id: SessionId) -> SessionRequestState {
        self.session_request_states
            .get(&session_id)
            .copied()
            .unwrap_or_default()
    }

    fn replace_selected_session(&mut self, selected_session_id: Option<SessionId>) {
        let previous_session_id =
            std::mem::replace(&mut self.selected_session_id, selected_session_id);
        if previous_session_id != selected_session_id
            && let Some(previous_session_id) = previous_session_id
        {
            self.release_dormant_session_follower(previous_session_id);
        }
    }

    fn release_dormant_session_follower(&mut self, session_id: SessionId) {
        let should_retain = should_retain_session_follower(
            self.selected_session_id == Some(session_id),
            &self.session_runtime_state(session_id),
            self.session_request_state(session_id),
        );
        if should_retain {
            return;
        }
        cancel_session_follower(&mut self.session_followers, session_id);
        self.loading_conversations.remove(&session_id);
    }

    fn set_session_request_state(&mut self, session_id: SessionId, state: SessionRequestState) {
        if state == SessionRequestState::Idle {
            self.session_request_states.remove(&session_id);
            self.session_request_command_ids.remove(&session_id);
        } else {
            self.session_request_states.insert(session_id, state);
        }
    }

    fn begin_session_request(
        &mut self,
        session_id: SessionId,
        state: SessionRequestState,
        command_id: String,
    ) {
        debug_assert_ne!(state, SessionRequestState::Idle);
        self.session_request_states.insert(session_id, state);
        self.session_request_command_ids
            .insert(session_id, command_id);
    }

    fn response_matches_session_request(
        &self,
        session_id: SessionId,
        state: SessionRequestState,
        response_id: Option<&str>,
    ) -> bool {
        session_response_matches_request(
            self.session_request_state(session_id),
            self.session_request_command_ids
                .get(&session_id)
                .map(String::as_str),
            state,
            response_id,
        )
    }

    fn set_session_submitting(
        &mut self,
        session_id: SessionId,
        submitted_message: ConversationMessage,
        command_id: String,
    ) {
        let baseline = self.current_follower_cursor(session_id);
        self.pending_prompt_messages.insert(
            session_id,
            PendingUserMessage {
                after_sequence: baseline,
                message: submitted_message,
            },
        );
        self.begin_session_request(session_id, SessionRequestState::Submitting, command_id);
    }

    fn follower_is_current(&self, session_id: SessionId, generation: u64) -> bool {
        session_follower_is_current(&self.session_followers, session_id, generation)
    }

    fn current_follower_cursor(&self, session_id: SessionId) -> u64 {
        self.session_followers
            .get(&session_id)
            .map_or(0, |follower| follower.cursor.load(Ordering::Acquire))
    }

    fn transition_session_request_state(
        &mut self,
        session_id: SessionId,
        from: SessionRequestState,
        to: SessionRequestState,
    ) -> bool {
        let mut state = self.session_request_state(session_id);
        if !state.transition(from, to) {
            return false;
        }
        self.set_session_request_state(session_id, state);
        true
    }

    fn submission_kind(&self) -> Result<Option<SubmissionKind>, &'static str> {
        if self.creating_new_session {
            if self.new_session_request_state != SessionRequestState::Idle {
                return Ok(None);
            }
            let Some((workspace_id, directory_id)) =
                self.selected_workspace_id.zip(self.creating_directory_id)
            else {
                return Err("Open a directory before creating a session.");
            };
            return Ok(Some(SubmissionKind::NewSession {
                workspace_id,
                directory_id,
            }));
        }

        let Some(session_id) = self.selected_session_id else {
            return Ok(None);
        };
        if self.loading_conversations.contains(&session_id) {
            return Ok(None);
        }
        if !self.session_followers.contains_key(&session_id) {
            return Err("Reconnect to the session before sending another message.");
        }
        if self.session_request_state(session_id) != SessionRequestState::Idle {
            return Ok(None);
        }
        Ok(Some(
            if self.session_runtime_state(session_id).has_active_turn() {
                SubmissionKind::Steer(session_id)
            } else {
                SubmissionKind::Prompt(session_id)
            },
        ))
    }

    fn select_session(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        self.creating_new_session = false;
        self.replace_selected_session(Some(session_id));
        if let Some((workspace_id, directory_id)) = self
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(session_workspace_ids)
        {
            self.selected_workspace_id = Some(workspace_id);
            self.creating_directory_id = Some(directory_id);
        }
        self.action_error = None;
        self.load_conversation(session_id, cx);
    }

    fn start_new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_new_session_for(None, window, cx);
    }

    fn start_new_session_for(
        &mut self,
        requested_target: Option<(WorkspaceId, DirectoryId)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.creating_new_session && self.new_session_request_state != SessionRequestState::Idle
        {
            return;
        }
        if let Some((workspace_id, directory_id)) = new_session_target(
            requested_target,
            self.selected_session().map(session_workspace_ids),
        ) {
            self.selected_workspace_id = Some(workspace_id);
            self.creating_directory_id = Some(directory_id);
        }
        let Some(workspace_id) = self
            .selected_workspace_id
            .or_else(|| self.workspaces.first().map(|workspace| workspace.id))
        else {
            self.open_workspace_modal(window, cx);
            return;
        };
        self.selected_workspace_id = Some(workspace_id);
        if self.creating_directory_id.is_none()
            || self
                .workspace_directory(workspace_id, self.creating_directory_id)
                .is_none()
        {
            self.creating_directory_id = self
                .workspaces
                .iter()
                .find(|workspace| workspace.id == workspace_id)
                .map(|workspace| workspace.primary_directory_id);
        }
        self.creating_new_session = true;
        self.replace_selected_session(None);
        self.new_session_messages.clear();
        self.pending_images.clear();
        self.action_error = None;
        self.composer.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn workspace_directory(
        &self,
        workspace_id: WorkspaceId,
        directory_id: Option<DirectoryId>,
    ) -> Option<&aetherflow_storage::Directory> {
        let directory_id = directory_id?;
        self.workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)?
            .directories
            .iter()
            .find(|directory| directory.id == directory_id)
    }

    fn composer_root(&self) -> Option<PathBuf> {
        let (workspace_id, directory_id) = if self.creating_new_session {
            self.selected_workspace_id.zip(self.creating_directory_id)?
        } else {
            self.selected_session().map(session_workspace_ids)?
        };
        self.workspace_directory(workspace_id, Some(directory_id))
            .map(|directory| directory.path.clone())
    }

    fn sync_composer_completion(&mut self, cx: &mut Context<Self>) {
        let root = self.composer_root();
        if !self.composer_completion.set_root(root.clone()) {
            return;
        }
        self.clear_composer_suggestions(cx);
        let Some(root) = root else {
            return;
        };
        let request_root = root.clone();
        let pi_executable = self.pi_executable.clone();
        let pi_runtime_path = self.pi_runtime_path.clone();
        let request = self.runtime.spawn(async move {
            let file_root = request_root.clone();
            let files = tokio::task::spawn_blocking(move || index_workspace_files(&file_root));
            let commands = discover_skill_commands(pi_executable, &request_root, pi_runtime_path);
            let (files, commands) = tokio::join!(files, commands);
            (
                files.map_err(|error| format!("file indexing task failed: {error}")),
                commands.map_err(|error| format!("{error:#}")),
            )
        });
        cx.spawn(async move |shell, cx| {
            let result = request.await;
            let _ = shell.update(cx, |shell, cx| {
                if shell.composer_completion.root().as_ref() != Some(&root) {
                    return;
                }
                match result {
                    Ok((files, commands)) => {
                        match files {
                            Ok(files) => shell.composer_completion.set_files(files),
                            Err(error) => {
                                eprintln!("Aetherflow could not index composer files: {error}")
                            }
                        }
                        match commands {
                            Ok(commands) => shell.composer_completion.set_commands(commands),
                            Err(error) => {
                                eprintln!("Aetherflow could not discover composer skills: {error}")
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("Aetherflow composer discovery task failed: {error}");
                    }
                }
                shell.refresh_composer_suggestions(cx);
            });
        })
        .detach();
    }

    fn refresh_composer_suggestions(&mut self, cx: &mut Context<Self>) {
        self.composer_suggestion_request = self.composer_suggestion_request.wrapping_add(1);
        let suggestion_request = self.composer_suggestion_request;
        let composer = self.composer.read(cx);
        let text = composer.value().to_string();
        let offset = composer.cursor();

        self.selected_composer_suggestion = 0;
        self.composer_suggestions.clear();
        let Some(request) = self.composer_completion.request(text, offset) else {
            cx.notify();
            return;
        };
        cx.notify();
        let source_text = request.source_text().to_owned();
        let source_offset = request.offset();
        let task = self.runtime.spawn_blocking(move || request.complete());
        cx.spawn(async move |shell, cx| {
            let result = task.await;
            let _ = shell.update(cx, |shell, cx| {
                if shell.composer_suggestion_request != suggestion_request {
                    return;
                }
                let composer = shell.composer.read(cx);
                let input_is_current =
                    composer.value().as_ref() == source_text && composer.cursor() == source_offset;
                if !input_is_current {
                    return;
                }
                shell.composer_suggestions = result.unwrap_or_default();
                shell.selected_composer_suggestion = 0;
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_composer_suggestions(&mut self, cx: &mut Context<Self>) {
        self.composer_suggestion_request = self.composer_suggestion_request.wrapping_add(1);
        if self.composer_suggestions.is_empty() {
            return;
        }
        self.composer_suggestions.clear();
        self.selected_composer_suggestion = 0;
        cx.notify();
    }

    fn move_composer_suggestion(&mut self, direction: isize, cx: &mut Context<Self>) {
        let count = self.composer_suggestions.len();
        if count == 0 {
            cx.propagate();
            return;
        }
        self.selected_composer_suggestion = match direction {
            -1 => self
                .selected_composer_suggestion
                .checked_sub(1)
                .unwrap_or(count - 1),
            1 => (self.selected_composer_suggestion + 1) % count,
            _ => self.selected_composer_suggestion,
        };
        cx.notify();
    }

    fn accept_composer_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(suggestion) = self
            .composer_suggestions
            .get(self.selected_composer_suggestion)
            .cloned()
        else {
            return false;
        };
        let current_text = self.composer.read(cx).value().to_string();
        let Some(completed) = suggestion.apply(&current_text) else {
            self.clear_composer_suggestions(cx);
            return false;
        };
        self.composer.update(cx, |input, cx| {
            input.set_value(completed, window, cx);
            input.focus(window, cx);
        });
        self.clear_composer_suggestions(cx);
        true
    }

    fn accept_composer_suggestion_at(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_composer_suggestion = index;
        self.accept_composer_suggestion(window, cx);
    }

    fn open_workspace_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace_modal_open {
            return;
        }
        self.workspace_modal_open = true;
        self.workspace_draft_directories.clear();
        self.workspace_modal_error = None;
        self.action_error = None;
        self.workspace_name.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn close_workspace_modal(&mut self, cx: &mut Context<Self>) {
        if self.is_creating_workspace {
            return;
        }
        self.workspace_modal_open = false;
        self.workspace_draft_directories.clear();
        self.workspace_modal_error = None;
        self.is_selecting_workspace_directories = false;
        cx.notify();
    }

    fn select_workspace_directories(&mut self, cx: &mut Context<Self>) {
        if self.is_selecting_workspace_directories || self.is_creating_workspace {
            return;
        }
        self.is_selecting_workspace_directories = true;
        self.workspace_modal_error = None;
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Open".into()),
        });
        cx.spawn(async move |shell, cx| {
            let selection = paths.await;
            let Some(shell) = shell.upgrade() else {
                return;
            };
            shell
                .update(cx, |shell, cx| match selection {
                    Ok(Ok(Some(paths))) => {
                        shell.is_selecting_workspace_directories = false;
                        for path in paths {
                            if !shell.workspace_draft_directories.contains(&path) {
                                shell.workspace_draft_directories.push(path);
                            }
                        }
                        cx.notify();
                    }
                    Ok(Ok(None)) => {
                        shell.is_selecting_workspace_directories = false;
                        cx.notify();
                    }
                    Ok(Err(error)) => {
                        shell.is_selecting_workspace_directories = false;
                        shell.workspace_modal_error =
                            Some(format!("Could not open directory picker: {error:#}"));
                        cx.notify();
                    }
                    Err(error) => {
                        shell.is_selecting_workspace_directories = false;
                        shell.workspace_modal_error =
                            Some(format!("Directory picker closed unexpectedly: {error}"));
                        cx.notify();
                    }
                })
                .ok();
        })
        .detach();
    }

    fn remove_workspace_directory_draft(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.workspace_draft_directories.len() && !self.is_creating_workspace {
            self.workspace_draft_directories.remove(index);
            cx.notify();
        }
    }

    fn create_workspace(&mut self, cx: &mut Context<Self>) {
        if self.is_creating_workspace {
            return;
        }
        let name = self.workspace_name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.workspace_modal_error = Some("Enter a Workspace name.".to_owned());
            cx.notify();
            return;
        }
        if self.workspace_draft_directories.is_empty() {
            self.workspace_modal_error = Some("Add at least one directory.".to_owned());
            cx.notify();
            return;
        }
        self.is_creating_workspace = true;
        self.workspace_modal_error = None;
        let paths = self.workspace_draft_directories.clone();
        let client = self.client.clone();
        let request = self
            .runtime
            .spawn(async move { client.create_workspace(name, paths).await });
        cx.spawn(async move |shell, cx| {
            let result = request
                .await
                .map_err(|error| format!("workspace task failed: {error}"))
                .and_then(|result| result.map_err(|error| format!("{error:#}")));
            let _ = shell.update(cx, |shell, cx| {
                shell.is_creating_workspace = false;
                match result {
                    Ok(workspace) => {
                        shell.selected_workspace_id = Some(workspace.id);
                        shell.creating_directory_id = Some(workspace.primary_directory_id);
                        shell.workspaces.push(workspace);
                        shell.workspace_modal_open = false;
                        shell.workspace_draft_directories.clear();
                        shell.workspace_modal_error = None;
                        shell.creating_new_session = true;
                        shell.replace_selected_session(None);
                        shell.new_session_messages.clear();
                        shell.pending_images.clear();
                        shell.action_error = None;
                    }
                    Err(error) => shell.workspace_modal_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn attach_dropped_images(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let mut errors = Vec::new();
        for path in paths {
            if self.pending_images.len() >= MAX_PENDING_IMAGES {
                errors.push(format!("You can attach up to {MAX_PENDING_IMAGES} images."));
                break;
            }
            if self.pending_images.iter().any(|image| image.path == *path) {
                continue;
            }
            match load_conversation_image(path) {
                Ok(image) => {
                    let attached_bytes = self
                        .pending_images
                        .iter()
                        .map(|pending| pending.image.data().len())
                        .sum::<usize>();
                    if attached_bytes.saturating_add(image.data().len()) > MAX_TOTAL_IMAGE_BYTES {
                        errors.push("Attachments must total no more than 6 MB.".to_owned());
                        break;
                    }
                    let id = self.next_pending_image_id;
                    self.next_pending_image_id = self.next_pending_image_id.wrapping_add(1);
                    self.pending_images.push(PendingImage {
                        id,
                        path: path.clone(),
                        image,
                    });
                }
                Err(error) => errors.push(error),
            }
        }
        self.action_error = (!errors.is_empty()).then(|| errors.join(" "));
        cx.notify();
    }

    fn remove_pending_image(&mut self, image_id: u64, cx: &mut Context<Self>) {
        self.pending_images.retain(|image| image.id != image_id);
        self.action_error = None;
        cx.notify();
    }

    fn load_conversation(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        self.conversation_scrolls.entry(session_id).or_default();
        if self.session_followers.contains_key(&session_id) {
            return;
        }
        let (cancel, mut cancelled) = oneshot::channel();
        let cursor = Arc::new(AtomicU64::new(0));
        let follower_cursor = Arc::clone(&cursor);
        let generation = self.next_follower_generation;
        self.next_follower_generation = self.next_follower_generation.wrapping_add(1);
        self.session_followers.insert(
            session_id,
            SessionFollowerHandle {
                generation,
                cancel,
                cursor,
            },
        );
        self.loading_conversations.insert(session_id);
        self.conversation_errors.remove(&session_id);
        self.conversation_warnings.remove(&session_id);

        let client = self.client.clone();
        let (updates, mut update_rx) = tokio::sync::mpsc::unbounded_channel();
        self.runtime.spawn(async move {
            let subscription = tokio::select! {
                _ = &mut cancelled => return,
                result = client.follow_session_events(
                    session_id,
                    0,
                    CONVERSATION_EVENT_PAGE_SIZE,
                ) => result,
            };
            let mut subscription = match subscription {
                Ok(subscription) => subscription,
                Err(error) => {
                    let _ = updates.send(SessionFollowerUpdate::Failed {
                        session_id,
                        generation,
                        error: format!("Could not follow session messages: {error:#}"),
                    });
                    return;
                }
            };
            let mut replay = subscription.take_replay();
            let mut attachment_warnings = Vec::new();
            for event in &mut replay {
                let hydration = tokio::select! {
                    _ = &mut cancelled => {
                        subscription.close().await;
                        return;
                    }
                    result = client.hydrate_event_attachments(event) => result,
                };
                if let Err(error) = hydration {
                    attachment_warnings.push(format!(
                        "Could not load attachment for event {}: {error:#}",
                        event.sequence
                    ));
                }
            }
            let replay_cursor = replay.last().map(|event| event.sequence);
            if updates
                .send(SessionFollowerUpdate::Loaded {
                    session_id,
                    generation,
                    events: replay,
                    attachment_warnings,
                })
                .is_err()
            {
                subscription.close().await;
                return;
            }
            if let Some(replay_cursor) = replay_cursor {
                follower_cursor.store(replay_cursor, Ordering::Release);
            }
            let mut reconnect_attempt = 0;
            loop {
                let next = tokio::select! {
                    _ = &mut cancelled => {
                        subscription.close().await;
                        return;
                    }
                    result = subscription.next() => result,
                };
                let mut event = match next {
                    Ok(Some(event)) => {
                        reconnect_attempt = 0;
                        event
                    }
                    Ok(None) => unreachable!("session subscriptions report closure as an error"),
                    Err(error) => {
                        subscription.close().await;
                        let mut last_error = error;
                        loop {
                            reconnect_attempt += 1;
                            if reconnect_attempt > SESSION_FOLLOW_RECONNECT_ATTEMPTS {
                                let cursor = follower_cursor.load(Ordering::Acquire);
                                let _ = updates.send(SessionFollowerUpdate::Failed {
                                    session_id,
                                    generation,
                                    error: format!(
                                        "Session event follower failed after {} reconnect attempts from sequence {cursor}: {last_error:#}",
                                        SESSION_FOLLOW_RECONNECT_ATTEMPTS,
                                    ),
                                });
                                return;
                            }
                            let delay = session_follow_reconnect_delay(reconnect_attempt);
                            tokio::select! {
                                _ = &mut cancelled => return,
                                _ = sleep(delay) => {}
                            }
                            let cursor = follower_cursor.load(Ordering::Acquire);
                            let reconnect = tokio::select! {
                                _ = &mut cancelled => return,
                                result = client.follow_session_events(
                                    session_id,
                                    cursor,
                                    CONVERSATION_EVENT_PAGE_SIZE,
                                ) => result,
                            };
                            match reconnect {
                                Ok(mut replacement) => {
                                    // Reconnect replay extends the transcript. Sending another
                                    // Loaded update would rebuild it and reintroduce the visual
                                    // reset that durable following is meant to avoid.
                                    let replay = replacement.take_replay();
                                    let made_progress = !replay.is_empty();
                                    for mut recovered in replay {
                                        let hydration = tokio::select! {
                                            _ = &mut cancelled => {
                                                replacement.close().await;
                                                return;
                                            }
                                            result = client.hydrate_event_attachments(&mut recovered) => result,
                                        };
                                        let attachment_warning = hydration.err().map(|error| {
                                            format!(
                                                "Could not load attachment for event {}: {error:#}",
                                                recovered.sequence
                                            )
                                        });
                                        let sequence = recovered.sequence;
                                        if updates
                                            .send(SessionFollowerUpdate::Event {
                                                generation,
                                                event: recovered,
                                                attachment_warning,
                                            })
                                            .is_err()
                                        {
                                            replacement.close().await;
                                            return;
                                        }
                                        follower_cursor.store(sequence, Ordering::Release);
                                    }
                                    subscription = replacement;
                                    if made_progress {
                                        reconnect_attempt = 0;
                                    }
                                    break;
                                }
                                Err(error) => last_error = error,
                            }
                        }
                        continue;
                    }
                };
                let hydration = tokio::select! {
                    _ = &mut cancelled => {
                        subscription.close().await;
                        return;
                    }
                    result = client.hydrate_event_attachments(&mut event) => result,
                };
                let attachment_warning = hydration.err().map(|error| {
                    format!(
                        "Could not load attachment for event {}: {error:#}",
                        event.sequence
                    )
                });
                let sequence = event.sequence;
                if updates
                    .send(SessionFollowerUpdate::Event {
                        generation,
                        event,
                        attachment_warning,
                    })
                    .is_err()
                {
                    subscription.close().await;
                    return;
                }
                follower_cursor.store(sequence, Ordering::Release);
            }
        });

        cx.spawn(async move |shell, cx| {
            while let Some(update) = update_rx.recv().await {
                let _ = shell.update(cx, |shell, cx| {
                    shell.apply_session_follower_update(update, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn retry_conversation(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        cancel_session_follower(&mut self.session_followers, session_id);
        self.conversation_errors.remove(&session_id);
        self.load_conversation(session_id, cx);
        cx.notify();
    }

    fn apply_session_follower_update(
        &mut self,
        update: SessionFollowerUpdate,
        cx: &mut Context<Self>,
    ) {
        match update {
            SessionFollowerUpdate::Loaded {
                session_id,
                generation,
                events,
                attachment_warnings,
            } => {
                if !self.follower_is_current(session_id, generation) {
                    return;
                }
                self.loading_conversations.remove(&session_id);
                if self.selected_session_id == Some(session_id) {
                    self.sessions_requiring_attention.remove(&session_id);
                }
                if attachment_warnings.is_empty() {
                    self.conversation_warnings.remove(&session_id);
                } else {
                    self.conversation_warnings.insert(
                        session_id,
                        summarize_attachment_warnings(&attachment_warnings),
                    );
                }
                let runtime_state = runtime_state_from_events(&events);
                reconcile_pending_steering_from_replay(
                    &mut self.pending_steering_messages,
                    session_id,
                    &events,
                    runtime_state.turn_phase,
                );
                let current_request_state = self.session_request_state(session_id);
                let pending_prompt = self.pending_prompt_messages.get(&session_id);
                let request_baseline = pending_prompt.map(|pending| pending.after_sequence);
                let request_turn_phase = request_baseline
                    .map_or(runtime_state.turn_phase, |baseline| {
                        runtime_state_from_events_after(&events, baseline).turn_phase
                    });
                let request_state =
                    reconcile_replayed_request_state(current_request_state, request_turn_phase);
                let replay_confirms_submission = pending_prompt.is_some_and(|pending| {
                    replay_contains_completed_user_after(
                        &events,
                        pending.after_sequence,
                        &pending.message,
                    )
                });
                let has_pending_prompt = pending_prompt.is_some();
                let replace_conversation = should_replace_conversation_from_replay(
                    self.conversations.contains_key(&session_id),
                    events.is_empty(),
                    has_pending_prompt,
                    replay_confirms_submission,
                );
                if replay_confirms_submission
                    || (has_pending_prompt && request_turn_phase == SessionTurnPhase::Settled)
                {
                    self.pending_prompt_messages.remove(&session_id);
                }
                self.set_session_request_state(session_id, request_state);
                match runtime_state.turn_phase {
                    SessionTurnPhase::Active => {
                        self.active_turn_started_at
                            .entry(session_id)
                            .or_insert_with(Instant::now);
                        self.set_agent_blob_state(session_id, AgentBlobState::Thinking);
                        self.schedule_working_duration_tick(cx);
                    }
                    SessionTurnPhase::Settled => {
                        self.previous_stream_texts.remove(&session_id);
                        self.set_agent_blob_state(session_id, AgentBlobState::Idle);
                        self.finish_turn_timing(session_id);
                    }
                    SessionTurnPhase::Unknown => {}
                }
                self.session_runtime_states
                    .insert(session_id, runtime_state);
                if replace_conversation {
                    self.conversations
                        .insert(session_id, conversation_from_events(&events));
                }
                self.conversation_scrolls
                    .get(&session_id)
                    .expect("loaded conversations have a scroll handle")
                    .scroll_to_bottom();
            }
            SessionFollowerUpdate::Event {
                generation,
                event,
                attachment_warning,
            } => {
                let session_id = event.session_id;
                if !self.follower_is_current(session_id, generation) {
                    return;
                }
                if let Some(warning) = attachment_warning {
                    self.conversation_warnings.insert(session_id, warning);
                }
                let follow = self.conversation_is_at_bottom(session_id);
                apply_runtime_event(
                    self.session_runtime_states.entry(session_id).or_default(),
                    &event,
                );
                self.apply_session_presentation_event(&event, cx);
                apply_conversation_event(self.conversations.entry(session_id).or_default(), &event);
                if let SessionEventPayload::Pi { message } = &event.payload
                    && is_tool_event(message.event())
                    && let Some(group_key) =
                        self.conversations[&session_id]
                            .iter()
                            .rev()
                            .find_map(|item| match item {
                                ConversationItem::ToolGroup(group) => Some(group.key().to_owned()),
                                ConversationItem::Message(_) => None,
                            })
                {
                    self.active_turn_tool_group_keys
                        .insert(session_id, group_key);
                }
                self.follow_conversation_if(session_id, follow);
            }
            SessionFollowerUpdate::Failed {
                session_id,
                generation,
                error,
            } => {
                if !self.follower_is_current(session_id, generation) {
                    return;
                }
                self.loading_conversations.remove(&session_id);
                self.session_followers.remove(&session_id);
                if self.session_request_state(session_id) != SessionRequestState::Submitting {
                    self.set_session_request_state(session_id, SessionRequestState::Idle);
                }
                self.conversation_errors.insert(session_id, error);
            }
        }
    }

    fn apply_session_presentation_event(&mut self, event: &SessionEvent, cx: &mut Context<Self>) {
        let session_id = event.session_id;
        if session_event_requests_sidebar_attention(self.selected_session_id, event) {
            self.sessions_requiring_attention.insert(session_id);
        }
        match &event.payload {
            SessionEventPayload::Stopped { error } => {
                self.set_session_request_state(session_id, SessionRequestState::Idle);
                self.previous_stream_texts.remove(&session_id);
                self.pending_prompt_messages.remove(&session_id);
                self.pending_steering_messages.remove(&session_id);
                self.set_agent_blob_state(session_id, AgentBlobState::Error);
                self.finish_turn_timing(session_id);
                if let Some(error) = error {
                    self.action_error = Some(error.clone());
                }
                self.release_dormant_session_follower(session_id);
            }
            SessionEventPayload::Pi { message } => match message.event() {
                PiEvent::AgentStart => {
                    self.transition_session_request_state(
                        session_id,
                        SessionRequestState::Submitting,
                        SessionRequestState::Idle,
                    );
                    self.active_turn_started_at
                        .entry(session_id)
                        .or_insert_with(Instant::now);
                    self.set_agent_blob_state(session_id, AgentBlobState::Thinking);
                    self.schedule_working_duration_tick(cx);
                }
                PiEvent::AgentEnd(_) => {}
                PiEvent::AgentSettled => {
                    self.set_session_request_state(session_id, SessionRequestState::Idle);
                    self.previous_stream_texts.remove(&session_id);
                    self.pending_prompt_messages.remove(&session_id);
                    self.pending_steering_messages.remove(&session_id);
                    self.set_agent_blob_state(session_id, AgentBlobState::Idle);
                    self.finish_turn_timing(session_id);
                    self.load_sessions(cx);
                    self.release_dormant_session_follower(session_id);
                }
                PiEvent::Response(response @ RpcResponse::Steer { .. }) => {
                    if self.response_matches_session_request(
                        session_id,
                        SessionRequestState::Steering,
                        response.id(),
                    ) {
                        self.set_session_request_state(session_id, SessionRequestState::Idle);
                        self.load_sessions(cx);
                    }
                }
                PiEvent::Response(response @ RpcResponse::Abort { .. }) => {
                    if self.response_matches_session_request(
                        session_id,
                        SessionRequestState::Cancelling,
                        response.id(),
                    ) {
                        self.set_session_request_state(session_id, SessionRequestState::Idle);
                    }
                }
                PiEvent::Response(response @ RpcResponse::Error { command, error, .. }) => {
                    match command.as_str() {
                        "prompt"
                            if self.response_matches_session_request(
                                session_id,
                                SessionRequestState::Submitting,
                                response.id(),
                            ) =>
                        {
                            self.set_session_request_state(session_id, SessionRequestState::Idle);
                            self.set_agent_blob_state(session_id, AgentBlobState::Error);
                            self.finish_turn_timing(session_id);
                            self.pending_prompt_messages.remove(&session_id);
                        }
                        "steer"
                            if self.response_matches_session_request(
                                session_id,
                                SessionRequestState::Steering,
                                response.id(),
                            ) =>
                        {
                            self.set_session_request_state(session_id, SessionRequestState::Idle);
                            discard_latest_pending_steering(
                                &mut self.pending_steering_messages,
                                session_id,
                            );
                        }
                        "abort"
                            if self.response_matches_session_request(
                                session_id,
                                SessionRequestState::Cancelling,
                                response.id(),
                            ) =>
                        {
                            self.set_session_request_state(session_id, SessionRequestState::Idle);
                        }
                        _ => return,
                    }
                    self.action_error = Some(error.clone());
                }
                PiEvent::MessageUpdate(update)
                    if matches!(
                        update.assistant_message_event,
                        AssistantMessageEvent::TextDelta { .. }
                    ) =>
                {
                    if let Some(previous) = trailing_assistant_text(
                        self.conversations
                            .get(&session_id)
                            .map_or(&[], Vec::as_slice),
                    ) {
                        self.previous_stream_texts
                            .insert(session_id, previous.to_owned());
                    } else {
                        self.previous_stream_texts.remove(&session_id);
                    }
                    self.set_agent_blob_state(session_id, AgentBlobState::Responding);
                }
                PiEvent::MessageEnd(_) => {
                    if let Some(completed) = completed_user_message(message.event()) {
                        reconcile_pending_prompt_message(
                            &mut self.pending_prompt_messages,
                            session_id,
                            event.sequence,
                            &completed,
                        );
                        reconcile_pending_steering_message(
                            &mut self.pending_steering_messages,
                            session_id,
                            event.sequence,
                            &completed,
                        );
                    }
                }
                event if is_tool_event(event) => {
                    self.set_agent_blob_state(session_id, AgentBlobState::Working);
                }
                _ => {}
            },
        }
    }

    fn conversation_is_at_bottom(&self, session_id: SessionId) -> bool {
        let content_offset_y = self
            .bottom_follow_animations
            .get(&session_id)
            .map_or(px(0.), |animation| animation.content_offset_y);
        self.conversation_scrolls
            .get(&session_id)
            .is_none_or(|scroll_handle| {
                is_near_animated_bottom(
                    scroll_handle.offset().y,
                    scroll_handle.max_offset().height,
                    content_offset_y,
                )
            })
    }

    fn follow_conversation_if(&mut self, session_id: SessionId, follow: bool) {
        if follow {
            let content_offset_y = self
                .bottom_follow_animations
                .get(&session_id)
                .map_or(px(0.), |animation| animation.content_offset_y);
            let previous_max_offset = unshifted_max_offset(
                self.conversation_scrolls
                    .get(&session_id)
                    .expect("selected conversations have a scroll handle")
                    .max_offset()
                    .height,
                content_offset_y,
            );
            self.bottom_follow_animations
                .entry(session_id)
                .or_default()
                .measured_max_offset
                .get_or_insert(previous_max_offset);
        }
    }

    fn schedule_bottom_follow(
        &mut self,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(animation) = self.bottom_follow_animations.get_mut(&session_id) else {
            return;
        };
        if animation.frame_scheduled {
            return;
        }
        animation.frame_scheduled = true;
        cx.on_next_frame(window, move |shell, _, cx| {
            shell.advance_bottom_follow(session_id, cx);
        });
    }

    fn advance_bottom_follow(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        let Some(scroll_handle) = self.conversation_scrolls.get(&session_id).cloned() else {
            self.bottom_follow_animations.remove(&session_id);
            return;
        };
        let current_offset = scroll_handle.offset();
        let now = Instant::now();
        let Some(animation) = self.bottom_follow_animations.get_mut(&session_id) else {
            return;
        };
        animation.frame_scheduled = false;

        if let Some(previous_max_offset) = animation.measured_max_offset.take() {
            if !is_near_bottom(current_offset.y, previous_max_offset) {
                self.bottom_follow_animations.remove(&session_id);
                cx.notify();
                return;
            }
            let new_max_offset = unshifted_max_offset(
                scroll_handle.max_offset().height,
                animation.content_offset_y,
            );
            let (scroll_y, content_offset_y) = pinned_bottom_offsets(
                previous_max_offset,
                new_max_offset,
                animation.content_offset_y,
            );
            scroll_handle.set_offset(point(current_offset.x, scroll_y));
            animation.content_offset_y = content_offset_y;
            animation.last_frame_at = Some(now);
            cx.notify();
            return;
        }

        if !is_near_animated_bottom(
            current_offset.y,
            scroll_handle.max_offset().height,
            animation.content_offset_y,
        ) {
            self.bottom_follow_animations.remove(&session_id);
            cx.notify();
            return;
        }

        let frame_duration =
            animation
                .last_frame_at
                .map_or(Duration::from_millis(16), |last_frame| {
                    now.saturating_duration_since(last_frame)
                        .min(Duration::from_millis(50))
                });
        let next_offset_y = next_content_shift_offset(animation.content_offset_y, frame_duration);

        if next_offset_y == px(0.) {
            self.bottom_follow_animations.remove(&session_id);
            cx.notify();
            return;
        }

        animation.content_offset_y = next_offset_y;
        animation.last_frame_at = Some(now);
        cx.notify();
    }

    fn submit_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.composer.read(cx).value().trim().to_owned();
        let conversation_images = self
            .pending_images
            .iter()
            .map(|pending| pending.image.clone())
            .collect::<Vec<_>>();
        if prompt.is_empty() && conversation_images.is_empty() {
            return;
        }
        let submission = match self.submission_kind() {
            Ok(Some(submission)) => submission,
            Ok(None) => return,
            Err(error) => {
                self.action_error = Some(error.to_owned());
                cx.notify();
                return;
            }
        };
        let attachment_uploads = conversation_images
            .iter()
            .map(|image| (image.mime_type.clone(), image.data().to_vec()))
            .collect::<Vec<_>>();

        let session_id = submission.session_id();
        let user_message = ConversationMessage {
            role: ConversationRole::User,
            text: prompt.clone(),
            images: conversation_images,
        };
        let submitted_message = user_message.clone();
        let command_id = match submission {
            SubmissionKind::Steer(_) => new_session_command_id("steer"),
            SubmissionKind::Prompt(_) | SubmissionKind::NewSession { .. } => {
                new_session_command_id("prompt")
            }
        };
        match submission {
            SubmissionKind::Steer(session_id) => {
                let after_sequence = self.current_follower_cursor(session_id);
                self.pending_steering_messages
                    .entry(session_id)
                    .or_default()
                    .push_back(PendingUserMessage {
                        after_sequence,
                        message: user_message,
                    });
            }
            SubmissionKind::Prompt(session_id) => {
                let follow = self.conversation_is_at_bottom(session_id);
                self.conversations
                    .entry(session_id)
                    .or_default()
                    .extend(turn_messages(user_message));
                self.follow_conversation_if(session_id, follow);
            }
            SubmissionKind::NewSession { .. } => {
                self.new_session_messages
                    .extend(turn_messages(user_message));
            }
        }

        self.composer
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.pending_images.clear();
        match submission {
            SubmissionKind::Steer(session_id) => {
                self.begin_session_request(
                    session_id,
                    SessionRequestState::Steering,
                    command_id.clone(),
                );
            }
            SubmissionKind::Prompt(session_id) => {
                self.set_session_submitting(session_id, submitted_message, command_id.clone());
                self.active_turn_started_at
                    .insert(session_id, Instant::now());
                self.set_agent_blob_state(session_id, AgentBlobState::Thinking);
            }
            SubmissionKind::NewSession { .. } => {
                self.new_session_request_state = SessionRequestState::Submitting;
                self.creating_turn_started_at = Some(Instant::now());
            }
        }
        self.schedule_working_duration_tick(cx);
        self.action_error = None;

        let client = self.client.clone();
        let (updates, mut update_rx) = tokio::sync::mpsc::unbounded_channel();
        self.runtime.spawn(async move {
            let mut attachments = Vec::with_capacity(attachment_uploads.len());
            for (media_type, bytes) in attachment_uploads {
                match client.upload_attachment(&media_type, bytes).await {
                    Ok(attachment) => attachments.push(attachment),
                    Err(error) => {
                        let error = format!("Could not upload attachment: {error:#}");
                        let update = match submission {
                            SubmissionKind::Steer(session_id) => PromptUpdate::SteeringFinished {
                                session_id,
                                error: Some(error),
                            },
                            _ => PromptUpdate::Failed { session_id, error },
                        };
                        let _ = updates.send(update);
                        return;
                    }
                }
            }
            if let SubmissionKind::Steer(session_id) = submission {
                let error = client
                    .steer_session_with_attachments_with_command_id(
                        session_id,
                        command_id,
                        prompt,
                        attachments,
                    )
                    .await
                    .err()
                    .map(|error| format!("Could not steer active turn: {error:#}"));
                let _ = updates.send(PromptUpdate::SteeringFinished { session_id, error });
                return;
            }
            let session_id = match submission {
                SubmissionKind::Prompt(session_id) => session_id,
                SubmissionKind::NewSession {
                    workspace_id,
                    directory_id,
                } => {
                    let mut options = CreateSessionOptions::new(workspace_id);
                    options.directory_id = Some(directory_id);
                    match client.create_session(options).await {
                        Ok(session_id) => {
                            let _ = updates.send(PromptUpdate::Created {
                                session_id,
                                command_id: command_id.clone(),
                            });
                            session_id
                        }
                        Err(error) => {
                            let _ = updates.send(PromptUpdate::Failed {
                                session_id: None,
                                error: format!("Could not create session: {error:#}"),
                            });
                            return;
                        }
                    }
                }
                SubmissionKind::Steer(_) => unreachable!("steering submissions return above"),
            };

            let error = client
                .send_prompt_session_with_attachments_with_command_id(
                    session_id,
                    command_id,
                    prompt,
                    attachments,
                )
                .await
                .err()
                .map(|error| format!("Could not prompt session: {error:#}"));
            let _ = updates.send(PromptUpdate::PromptDispatchFinished { session_id, error });
        });

        cx.spawn(async move |shell, cx| {
            while let Some(update) = update_rx.recv().await {
                let finished = matches!(
                    update,
                    PromptUpdate::PromptDispatchFinished { .. }
                        | PromptUpdate::SteeringFinished { .. }
                        | PromptUpdate::Failed { .. }
                );
                let _ = shell.update(cx, |shell, cx| {
                    shell.apply_prompt_update(update, cx);
                    cx.notify();
                });
                if finished {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn apply_prompt_update(&mut self, update: PromptUpdate, cx: &mut Context<Self>) {
        match update {
            PromptUpdate::Created {
                session_id,
                command_id,
            } => {
                self.replace_selected_session(Some(session_id));
                self.creating_new_session = false;
                self.new_session_request_state = SessionRequestState::Idle;
                self.active_turn_started_at.insert(
                    session_id,
                    self.creating_turn_started_at
                        .take()
                        .unwrap_or_else(Instant::now),
                );
                self.set_agent_blob_state(session_id, AgentBlobState::Thinking);
                let messages = std::mem::take(&mut self.new_session_messages);
                let submitted_message = optimistic_prompt_message(&messages)
                    .cloned()
                    .expect("new sessions have an optimistic prompt");
                self.set_session_submitting(session_id, submitted_message, command_id);
                self.conversations.insert(session_id, messages);
                self.conversation_scrolls
                    .entry(session_id)
                    .or_default()
                    .scroll_to_bottom();
                self.load_conversation(session_id, cx);
                self.load_sessions(cx);
            }
            PromptUpdate::PromptDispatchFinished { session_id, error } => {
                if let Some(error) = error {
                    self.set_session_request_state(session_id, SessionRequestState::Idle);
                    self.pending_prompt_messages.remove(&session_id);
                    self.set_agent_blob_state(session_id, AgentBlobState::Error);
                    self.finish_turn_timing(session_id);
                    self.action_error = Some(error);
                }
            }
            PromptUpdate::SteeringFinished { session_id, error } => {
                if let Some(error) = error {
                    self.transition_session_request_state(
                        session_id,
                        SessionRequestState::Steering,
                        SessionRequestState::Idle,
                    );
                    discard_latest_pending_steering(
                        &mut self.pending_steering_messages,
                        session_id,
                    );
                    self.action_error = Some(error);
                }
            }
            PromptUpdate::Failed { session_id, error } => {
                if let Some(session_id) = session_id {
                    self.previous_stream_texts.remove(&session_id);
                    self.set_session_request_state(session_id, SessionRequestState::Idle);
                    self.pending_prompt_messages.remove(&session_id);
                    self.set_agent_blob_state(session_id, AgentBlobState::Error);
                    self.finish_turn_timing(session_id);
                } else {
                    self.new_session_request_state = SessionRequestState::Idle;
                    self.creating_turn_started_at = None;
                }
                self.action_error = Some(error);
            }
        }
    }

    fn set_agent_blob_state(&mut self, session_id: SessionId, state: AgentBlobState) {
        let transition = self
            .agent_blob_transitions
            .entry(session_id)
            .or_insert_with(AgentBlobTransition::idle);
        if transition.to == state {
            return;
        }
        *transition = AgentBlobTransition {
            from: transition.to,
            to: state,
            started_at: Instant::now(),
        };
    }

    fn finish_turn_timing(&mut self, session_id: SessionId) {
        let Some(started_at) = self.active_turn_started_at.remove(&session_id) else {
            return;
        };
        let Some(group_key) = self.active_turn_tool_group_keys.remove(&session_id) else {
            return;
        };
        self.completed_tool_group_durations
            .insert(group_key, started_at.elapsed());
    }

    fn schedule_working_duration_tick(&mut self, cx: &mut Context<Self>) {
        if self.working_duration_tick_scheduled {
            return;
        }
        self.working_duration_tick_scheduled = true;
        cx.spawn(async move |shell, cx| {
            Timer::after(Duration::from_secs(1)).await;
            let Some(shell) = shell.upgrade() else {
                return;
            };
            shell
                .update(cx, |shell, cx| {
                    shell.working_duration_tick_scheduled = false;
                    if shell.new_session_request_state != SessionRequestState::Idle
                        || shell
                            .session_runtime_states
                            .values()
                            .any(SessionRuntimeState::has_active_turn)
                    {
                        cx.notify();
                        shell.schedule_working_duration_tick(cx);
                    }
                })
                .ok();
        })
        .detach();
    }

    fn cancel_turn(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.selected_session_id else {
            return;
        };
        let command_id = new_session_command_id("abort");
        if !self.session_runtime_state(session_id).has_active_turn()
            || self.session_request_state(session_id) != SessionRequestState::Idle
        {
            return;
        }
        self.begin_session_request(
            session_id,
            SessionRequestState::Cancelling,
            command_id.clone(),
        );

        self.action_error = None;
        let client = self.client.clone();
        let request = self.runtime.spawn(async move {
            client
                .cancel_turn_with_command_id(session_id, command_id)
                .await
                .map_err(|error| format!("Could not cancel turn: {error:#}"))
        });

        cx.spawn(async move |shell, cx| {
            let result = request
                .await
                .map_err(|error| format!("cancel request task failed: {error}"))
                .and_then(|result| result);
            let _ = shell.update(cx, |shell, cx| {
                if let Err(error) = result {
                    shell.transition_session_request_state(
                        session_id,
                        SessionRequestState::Cancelling,
                        SessionRequestState::Idle,
                    );
                    shell.action_error = Some(error);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn archive_active_session(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = archive_target_session_id(self.selected_session_id, &self.sessions)
        else {
            return;
        };
        self.set_session_archived(session_id, true, cx);
    }

    fn set_session_archived(
        &mut self,
        session_id: SessionId,
        archived: bool,
        cx: &mut Context<Self>,
    ) {
        self.action_error = None;
        let client = self.client.clone();
        let request = self.runtime.spawn(async move {
            client
                .set_session_archived(session_id, archived)
                .await
                .map_err(|error| format!("{error:#}"))
        });

        cx.spawn(async move |shell, cx| {
            let result = request
                .await
                .map_err(|error| format!("session request task failed: {error}"))
                .and_then(|result| result);
            let _ = shell.update(cx, |shell, cx| {
                match result {
                    Ok(updated) => {
                        if updated.archived {
                            shell.sessions_requiring_attention.remove(&updated.id);
                        }
                        if let Some(session) = shell
                            .sessions
                            .iter_mut()
                            .find(|session| session.id == updated.id)
                        {
                            *session = updated;
                        }
                        shell
                            .sessions
                            .sort_by_key(|session| Reverse(session.updated_at_ms));
                    }
                    Err(error) => shell.action_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_session_row(
        &self,
        session: SessionDescriptor,
        index: usize,
        nested: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.selected_session_id == Some(session.id);
        let group = format!("session-row-{}", session.id);
        let title = session_title(&session);
        let activity = relative_time(session.updated_at_ms, current_time_ms());
        let indicator = session_sidebar_indicator(
            selected,
            &self.session_runtime_state(session.id),
            self.session_request_state(session.id),
            self.sessions_requiring_attention.contains(&session.id),
        );
        let archived = session.archived;

        div()
            .group(group.clone())
            .id(("session", index))
            .relative()
            .mb_0p5()
            .h(px(SESSION_ROW_HEIGHT))
            // Matches the workspace name inset: px_3 + size_4 folder + gap_2.
            .when(nested, |row| row.pl_9().pr_3())
            .when(!nested, |row| row.px_3())
            .rounded_lg()
            .cursor_pointer()
            .when(selected, |style| style.bg(rgb(0x2b2d2f)))
            .hover(|style| style.bg(rgb(0x252729)))
            .on_click(cx.listener(move |shell, _, _, cx| {
                shell.select_session(session.id, cx);
                cx.notify();
            }))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(rgb(0xd6d7d9))
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(rgb(0x74777a))
                            .group_hover(group.clone(), |style| style.opacity(0.))
                            .when(indicator == SessionSidebarIndicator::Working, |status| {
                                status.child(render_session_working_indicator(session.id))
                            })
                            .when(indicator == SessionSidebarIndicator::Attention, |status| {
                                status.child(render_session_attention_pip())
                            })
                            .when(indicator == SessionSidebarIndicator::None, |status| {
                                status.child(activity)
                            }),
                    ),
            )
            .child(
                div()
                    .id(("archive-session", index))
                    .absolute()
                    .right_2()
                    .top(px(SESSION_ROW_ACTION_TOP))
                    .h(px(SESSION_ROW_ACTION_HEIGHT))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded_md()
                    .bg(rgb(0x343638))
                    .opacity(0.)
                    .group_hover(group, |style| style.opacity(1.))
                    .hover(|style| style.bg(rgb(0x414447)))
                    .text_xs()
                    .text_color(rgb(0xaeb1b5))
                    .child(if archived { "Restore" } else { "Archive" })
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        cx.stop_propagation();
                        shell.set_session_archived(session.id, !archived, cx);
                    })),
            )
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> Div {
        let mut list = div()
            .id("session-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .pt(px(72.))
            .pb_2();

        match &self.load_state {
            SessionLoadState::Loading => {
                list = list.child(
                    div()
                        .p_3()
                        .text_sm()
                        .text_color(rgb(0x8b93a1))
                        .child("Loading sessions…"),
                );
            }
            SessionLoadState::Failed(error) => {
                let error = error.clone();
                list = list.child(
                    div()
                        .p_3()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .text_sm()
                        .child(div().text_color(rgb(0xf29b9b)).child("Daemon unavailable"))
                        .child(div().text_color(rgb(0x8b93a1)).child(truncate(&error, 120)))
                        .child(
                            div()
                                .id("retry-sessions")
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .bg(rgb(0x2a303b))
                                .hover(|style| style.bg(rgb(0x353d4a)))
                                .cursor_pointer()
                                .text_color(rgb(0xe7eaf0))
                                .child("Retry")
                                .on_click(cx.listener(|shell, _, _, cx| {
                                    shell.connect_daemon(cx);
                                    cx.notify();
                                })),
                        ),
                );
            }
            SessionLoadState::Loaded => {
                list = list.child(
                    div()
                        .group("workspaces-heading")
                        .h(px(28.))
                        .px_3()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .text_color(rgb(0x66696d))
                        .child("Workspaces")
                        .child(
                            div()
                                .id("create-workspace")
                                .size(px(24.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_md()
                                .cursor_pointer()
                                .opacity(0.)
                                .group_hover("workspaces-heading", |action| action.opacity(1.))
                                .hover(|style| style.bg(rgb(0x2b2d2f)).text_color(rgb(0xd6d7d9)))
                                .child(Icon::new(IconName::Plus).size_4().text_color(rgb(0x8b8e92)))
                                .on_click(cx.listener(|shell, _, window, cx| {
                                    shell.open_workspace_modal(window, cx);
                                })),
                        ),
                );

                for (workspace_index, workspace) in self.workspaces.iter().enumerate() {
                    let workspace_id = workspace.id;
                    let primary_directory_id = workspace.primary_directory_id;
                    let workspace_collapsed = self.collapsed_workspace_ids.contains(&workspace_id);
                    let transition_version = self
                        .workspace_disclosure_transition_versions
                        .get(&workspace_id)
                        .copied();
                    let group = format!("workspace-row-{workspace_id}");
                    list = list.child(
                        div()
                            .group(group.clone())
                            .id(("workspace", workspace_index))
                            .relative()
                            .mt_2()
                            .h(px(32.))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .child(render_workspace_folder_icon(
                                workspace_id,
                                workspace_collapsed,
                                transition_version,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .text_color(rgb(0xd6d7d9))
                                    .child(workspace.name.clone()),
                            )
                            .child(
                                div()
                                    .id(("new-workspace-session", workspace_index))
                                    .size(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .opacity(0.)
                                    .group_hover(group, |action| action.opacity(1.))
                                    .hover(|style| style.bg(rgb(0x3a3c3f)))
                                    .child(
                                        Icon::new(IconName::Plus)
                                            .size_4()
                                            .text_color(rgb(0xb8bbc0)),
                                    )
                                    .on_click(cx.listener(move |shell, _, window, cx| {
                                        cx.stop_propagation();
                                        shell.start_new_session_for(
                                            Some((workspace_id, primary_directory_id)),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                shell.toggle_workspace(workspace_id, cx);
                            })),
                    );
                    if !workspace_collapsed {
                        for (index, session) in self.sessions.iter().enumerate() {
                            if !session.archived && session_workspace_id(session) == workspace_id {
                                list = list.child(self.render_session_row(
                                    session.clone(),
                                    index,
                                    true,
                                    cx,
                                ));
                            }
                        }
                    }
                }

                if self.workspaces.is_empty() && self.sessions.is_empty() {
                    list = list.child(
                        div()
                            .px_3()
                            .pt_3()
                            .text_sm()
                            .text_color(rgb(0x8b93a1))
                            .child("Create a Workspace to start."),
                    );
                }

                if self.sessions.iter().any(|session| session.archived) {
                    let archived_sessions_collapsed = self.archived_sessions_collapsed;
                    list = list.child(
                        div()
                            .id("archived-sessions-toggle")
                            .mt_5()
                            .px_3()
                            .pb_2()
                            .text_xs()
                            .text_color(rgb(0x66696d))
                            .cursor_pointer()
                            .hover(|style| style.text_color(rgb(0x929599)))
                            .child("Archived")
                            .on_click(cx.listener(|shell, _, _, cx| {
                                shell.toggle_archived_sessions(cx);
                            })),
                    );
                    if !archived_sessions_collapsed {
                        for (index, session) in self.sessions.iter().enumerate() {
                            if session.archived {
                                list = list.child(self.render_session_row(
                                    session.clone(),
                                    index,
                                    false,
                                    cx,
                                ));
                            }
                        }
                    }
                }

                if let Some(error) = &self.action_error {
                    list = list.child(
                        div()
                            .mt_3()
                            .px_3()
                            .text_xs()
                            .text_color(rgb(0xf29b9b))
                            .child(truncate(error, 100)),
                    );
                }
            }
        }

        div()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgba(0x101318d9))
            .border_r_1()
            .border_color(rgb(0x2a303b))
            .child(list)
    }

    fn render_workspace_modal(&self, cx: &mut Context<Self>) -> Div {
        let can_create = !self.workspace_name.read(cx).value().trim().is_empty()
            && !self.workspace_draft_directories.is_empty()
            && !self.is_creating_workspace;
        let mut directories = div().flex().flex_col().gap_2();
        for (index, path) in self.workspace_draft_directories.iter().enumerate() {
            let path_text = path.display().to_string();
            directories = directories.child(
                div()
                    .id(("workspace-directory-draft", index))
                    .h(px(38.))
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_lg()
                    .bg(rgb(0x202225))
                    .border_1()
                    .border_color(rgb(0x303338))
                    .child(
                        Icon::new(IconName::Folder)
                            .size_4()
                            .text_color(rgb(0xaeb1b5)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(rgb(0xd6d7d9))
                            .child(path_text),
                    )
                    .child(
                        div()
                            .id(("remove-workspace-directory", index))
                            .size(px(24.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x34373b)))
                            .child(
                                Icon::new(IconName::Close)
                                    .size_4()
                                    .text_color(rgb(0x8b8e92)),
                            )
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                shell.remove_workspace_directory_draft(index, cx);
                            })),
                    ),
            );
        }

        div()
            .absolute()
            .top_0()
            .right_0()
            .bottom_0()
            .left_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x00000099))
            .child(
                div()
                    .w(px(640.))
                    .max_h(px(680.))
                    .mx_6()
                    .p_6()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .rounded_2xl()
                    .border_1()
                    .border_color(rgb(0x2a2d31))
                    .bg(rgb(0x17191c))
                    .shadow_xl()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("Create workspace"),
                            )
                            .child(
                                div()
                                    .id("close-workspace-modal")
                                    .size(px(28.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(0x292c30)))
                                    .child(
                                        Icon::new(IconName::Close)
                                            .size_4()
                                            .text_color(rgb(0xaeb1b5)),
                                    )
                                    .on_click(cx.listener(|shell, _, _, cx| {
                                        shell.close_workspace_modal(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .h(px(44.))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded_lg()
                            .border_1()
                            .border_color(rgb(0x626aa5))
                            .bg(rgb(0x1b1d20))
                            .child(
                                Icon::new(IconName::Folder)
                                    .size_4()
                                    .text_color(rgb(0xb8bbc0)),
                            )
                            .child(
                                Input::new(&self.workspace_name)
                                    .appearance(false)
                                    .bordered(false)
                                    .focus_bordered(false)
                                    .flex_1()
                                    .disabled(self.is_creating_workspace),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Directories"),
                    )
                    .child(directories)
                    .child(
                        div()
                            .id("add-workspace-directories")
                            .min_h(px(112.))
                            .px_4()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .rounded_lg()
                            .border_1()
                            .border_color(rgb(0x303338))
                            .bg(rgb(0x1b1d20))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x202327)).border_color(rgb(0x3b3f45)))
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size_5()
                                    .text_color(rgb(0x8b8e92)),
                            )
                            .child(div().text_sm().text_color(rgb(0xd6d7d9)).child(
                                if self.is_selecting_workspace_directories {
                                    "Opening directory picker…"
                                } else {
                                    "Add directories Aetherflow can read and edit"
                                },
                            ))
                            .on_click(cx.listener(|shell, _, _, cx| {
                                shell.select_workspace_directories(cx);
                            })),
                    )
                    .when_some(self.workspace_modal_error.clone(), |modal, error| {
                        modal.child(
                            div()
                                .text_sm()
                                .text_color(rgb(0xf29b9b))
                                .child(truncate(&error, 180)),
                        )
                    })
                    .child(
                        div()
                            .mt_2()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_3()
                            .child(
                                div()
                                    .id("cancel-workspace-modal")
                                    .h(px(38.))
                                    .px_4()
                                    .flex()
                                    .items_center()
                                    .rounded_lg()
                                    .cursor_pointer()
                                    .text_sm()
                                    .text_color(rgb(0xaeb1b5))
                                    .hover(|style| style.bg(rgb(0x24272b)))
                                    .child("Cancel")
                                    .on_click(cx.listener(|shell, _, _, cx| {
                                        shell.close_workspace_modal(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("submit-workspace-modal")
                                    .h(px(38.))
                                    .px_4()
                                    .flex()
                                    .items_center()
                                    .rounded_lg()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .when(can_create, |button| {
                                        button
                                            .cursor_pointer()
                                            .bg(rgb(0xe7eaf0))
                                            .text_color(rgb(0x181a1d))
                                            .hover(|style| style.bg(rgb(0xffffff)))
                                    })
                                    .when(!can_create, |button| {
                                        button.bg(rgb(0x2a2d31)).text_color(rgb(0x696d72))
                                    })
                                    .child(if self.is_creating_workspace {
                                        "Creating…"
                                    } else {
                                        "Create workspace"
                                    })
                                    .on_click(cx.listener(|shell, _, _, cx| {
                                        shell.create_workspace(cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_main_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let panel = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgba(0x101318d9));

        if self.creating_new_session {
            return panel
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .text_color(rgb(0x74777a))
                        .child("Send a message to start a new session."),
                )
                .child(self.render_composer(cx));
        }

        let Some(session_id) = self.selected_session_id else {
            return panel.child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(rgb(0x8b93a1))
                    .child(
                        div()
                            .text_lg()
                            .text_color(rgb(0xe7eaf0))
                            .child("Aetherflow"),
                    )
                    .child("Select a session to open it."),
            );
        };

        let title = self
            .selected_session()
            .map(session_title)
            .unwrap_or_else(|| format!("Session {}", short_id(session_id)));

        panel
            .child(
                div()
                    .h(px(64.))
                    .px_6()
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(rgb(0x2a303b))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title)),
            )
            .child(self.render_conversation(session_id, window, cx))
            .child(self.render_composer(cx))
    }

    fn render_conversation(
        &mut self,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.schedule_bottom_follow(session_id, window, cx);
        let content_offset_y = self
            .bottom_follow_animations
            .get(&session_id)
            .map_or(px(0.), |animation| animation.content_offset_y);
        let scroll_handle = self
            .conversation_scrolls
            .get(&session_id)
            .expect("selected conversations have a scroll handle")
            .clone();
        let conversation = div()
            .id("conversation")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&scroll_handle)
            .px_8()
            .py_6()
            .flex()
            .flex_col()
            .text_size(px(CHAT_FONT_SIZE));

        if self.loading_conversations.contains(&session_id) {
            return conversation
                .items_center()
                .justify_center()
                .text_color(rgb(0x74777a))
                .child("Loading messages…");
        }

        if let Some(error) = self.conversation_errors.get(&session_id) {
            let retry_session_id = session_id;
            return conversation
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(rgb(0xf29b9b))
                .child("Could not load messages")
                .child(
                    div()
                        .max_w(px(520.))
                        .text_xs()
                        .text_color(rgb(0x8b93a1))
                        .child(truncate(error, 180)),
                )
                .child(
                    div()
                        .id("retry-conversation")
                        .mt_2()
                        .h(px(36.))
                        .px_4()
                        .flex()
                        .items_center()
                        .rounded_lg()
                        .cursor_pointer()
                        .bg(rgb(0x2d333e))
                        .text_color(rgb(0xe7eaf0))
                        .hover(|style| style.bg(rgb(0x383f4c)))
                        .child("Retry")
                        .on_click(cx.listener(move |shell, _, _, cx| {
                            shell.retry_conversation(retry_session_id, cx);
                        })),
                );
        }

        let conversation = conversation.when_some(
            self.conversation_warnings.get(&session_id).cloned(),
            |conversation, warning| {
                conversation.child(
                    div()
                        .mb_4()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(0x2c2820))
                        .text_xs()
                        .text_color(rgb(0xd8b879))
                        .child(format!(
                            "Some images are unavailable. {}",
                            truncate(&warning, 180)
                        )),
                )
            },
        );

        let messages = self
            .conversations
            .get(&session_id)
            .map_or(&[][..], Vec::as_slice);
        let has_pending_steering_messages = self
            .pending_steering_messages
            .get(&session_id)
            .is_some_and(|messages| !messages.is_empty());
        if messages.is_empty() && !has_pending_steering_messages {
            return conversation
                .items_center()
                .justify_center()
                .text_color(rgb(0x74777a))
                .child("Send a message to continue this session.");
        }

        let session_has_active_turn = self.session_runtime_state(session_id).has_active_turn()
            || self.session_request_state(session_id) == SessionRequestState::Submitting;
        let active_turn_elapsed = self
            .active_turn_started_at
            .get(&session_id)
            .map(Instant::elapsed);
        let agent_blob_transition = self
            .agent_blob_transitions
            .get(&session_id)
            .copied()
            .unwrap_or_else(AgentBlobTransition::idle);
        let mut transcript = div()
            .relative()
            .top(content_offset_y)
            .w_full()
            .flex()
            .flex_col()
            .gap_5();
        for (index, item) in messages.iter().enumerate() {
            transcript = match item {
                ConversationItem::Message(message) => {
                    let is_empty_assistant = message.role == ConversationRole::Assistant
                        && message.text.is_empty()
                        && message.images.is_empty();
                    if !should_render_conversation_item(
                        item,
                        index,
                        messages.len(),
                        session_has_active_turn,
                    ) {
                        continue;
                    }

                    match message.role {
                        ConversationRole::User => transcript.child(
                            div()
                                .id(("user-message", index))
                                .w_full()
                                .flex()
                                .justify_end()
                                .child(
                                    div()
                                        .max_w(px(640.))
                                        .px_4()
                                        .py_3()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .rounded_xl()
                                        .bg(rgb(0x25282d))
                                        .when(!message.images.is_empty(), |bubble| {
                                            bubble.child(render_conversation_images(
                                                &message.images,
                                                format!("user-{session_id}-{index}"),
                                            ))
                                        })
                                        .when(!message.text.is_empty(), |bubble| {
                                            bubble.child(
                                                TextView::markdown(
                                                    ("user-markdown", index),
                                                    message.text.clone(),
                                                    window,
                                                    cx,
                                                )
                                                .style(conversation_markdown_style(cx))
                                                .selectable(true)
                                                .w_full(),
                                            )
                                        }),
                                ),
                        ),
                        ConversationRole::Assistant => {
                            let content = if is_empty_assistant {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(render_agent_blob(session_id, agent_blob_transition))
                                    .child(render_working_text(
                                        format!("assistant-{session_id}-{index}"),
                                        active_turn_elapsed.unwrap_or_default(),
                                    ))
                                    .into_any_element()
                            } else {
                                let is_transcript_tail = index == messages.len().saturating_sub(1);
                                let is_live_tail = session_has_active_turn && is_transcript_tail;
                                let message_content = div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .when(!message.images.is_empty(), |content| {
                                        content.child(render_conversation_images(
                                            &message.images,
                                            format!("assistant-{session_id}-{index}"),
                                        ))
                                    })
                                    .when(!message.text.is_empty(), |content| {
                                        content.child(render_assistant_markdown(
                                            session_id,
                                            index,
                                            message,
                                            is_live_tail,
                                            self.previous_stream_texts
                                                .get(&session_id)
                                                .filter(|_| is_live_tail)
                                                .map(String::as_str),
                                            window,
                                            cx,
                                        ))
                                    });
                                div()
                                    .flex()
                                    .items_start()
                                    .gap_3()
                                    .child(div().size(px(AGENT_BLOB_SIZE)).flex_none().when(
                                        is_transcript_tail,
                                        |slot| {
                                            slot.child(render_agent_blob(
                                                session_id,
                                                agent_blob_transition,
                                            ))
                                        },
                                    ))
                                    .child(message_content.flex_1().min_w_0().max_w(px(720.)))
                                    .into_any_element()
                            };
                            transcript.child(
                                div()
                                    .id(("assistant-message", index))
                                    .w_full()
                                    .max_w(px(764.))
                                    .text_color(rgb(0xd6d7d9))
                                    .child(content),
                            )
                        }
                    }
                }
                ConversationItem::ToolGroup(group) => {
                    let has_running_tool = group
                        .calls
                        .iter()
                        .any(|call| call.status == ToolStatus::Running);
                    let show_activity = tool_group_shows_activity(
                        session_has_active_turn,
                        index,
                        messages.len(),
                        has_running_tool,
                    );
                    transcript.child(self.render_tool_group(
                        group,
                        show_activity,
                        AgentTurnPresentation {
                            session_id,
                            blob_transition: agent_blob_transition,
                            elapsed: active_turn_elapsed,
                        },
                        window,
                        cx,
                    ))
                }
            };
        }

        for (index, pending) in self
            .pending_steering_messages
            .get(&session_id)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let message = &pending.message;
            transcript = transcript.child(
                div()
                    .id(("pending-steering-message", index))
                    .w_full()
                    .flex()
                    .justify_end()
                    .opacity(0.72)
                    .child(
                        div()
                            .max_w(px(640.))
                            .px_4()
                            .py_3()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .rounded_xl()
                            .bg(rgb(0x25282d))
                            .when(!message.images.is_empty(), |bubble| {
                                bubble.child(render_conversation_images(
                                    &message.images,
                                    format!("pending-steering-{session_id}-{index}"),
                                ))
                            })
                            .when(!message.text.is_empty(), |bubble| {
                                bubble.child(
                                    TextView::markdown(
                                        ("pending-steering-markdown", index),
                                        message.text.clone(),
                                        window,
                                        cx,
                                    )
                                    .style(conversation_markdown_style(cx))
                                    .selectable(true)
                                    .w_full(),
                                )
                            })
                            .child(div().text_xs().text_color(rgb(0x85898f)).child("Steering…")),
                    ),
            );
        }

        conversation.child(transcript)
    }

    fn render_tool_group(
        &self,
        group: &ToolGroup,
        show_activity: bool,
        agent_turn: AgentTurnPresentation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let group_key = group.key().to_owned();
        let open = tool_group_is_open(self.tool_group_expansion.get(&group_key).copied());
        let toggle_group_key = group_key.clone();
        let mut container =
            div().w_full().max_w(px(764.)).text_sm().child(
                div()
                    .id(SharedString::from(format!("tool-group-{group_key}")))
                    .h(px(36.))
                    .flex()
                    .items_center()
                    .gap_3()
                    .cursor_pointer()
                    .text_color(rgb(0x85898f))
                    .hover(|style| style.text_color(rgb(0xb5b8bd)))
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell
                            .tool_group_expansion
                            .insert(toggle_group_key.clone(), !open);
                        cx.notify();
                    }))
                    .child(div().size(px(AGENT_BLOB_SIZE)).flex_none().when(
                        show_activity,
                        |slot| {
                            slot.child(render_agent_blob(
                                agent_turn.session_id,
                                agent_turn.blob_transition,
                            ))
                        },
                    ))
                    .child(render_tool_group_summary(
                        group.summary(),
                        &group_key,
                        show_activity,
                        group.calls.len(),
                        group
                            .calls
                            .iter()
                            .filter(|call| call.status == ToolStatus::Failed)
                            .count(),
                        agent_turn.elapsed,
                        self.completed_tool_group_durations.get(&group_key).copied(),
                    )),
            );

        if open {
            container = container.child(
                div()
                    .ml(px(44.))
                    .pl_4()
                    .border_l_1()
                    .border_color(rgb(0x2c3036))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(
                        group
                            .calls
                            .iter()
                            .map(|call| self.render_tool_call(call, window, cx)),
                    ),
            );
        }

        container
            .relative()
            .with_animation(
                SharedString::from(format!("tool-group-reveal-{group_key}")),
                transcript_reveal_animation(),
                |group, delta| group.top(px(4.) - delta * px(4.)).opacity(delta),
            )
            .into_any_element()
    }

    fn render_tool_call(
        &self,
        call: &ToolCallView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let expanded = self.expanded_tool_calls.contains(&call.id);
        let call_id = call.id.clone();
        let status_color = match call.status {
            ToolStatus::Running => rgb(0x8f96d9),
            ToolStatus::Succeeded => rgb(0x7f858b),
            ToolStatus::Failed => rgb(0xe28b8b),
        };
        let status_icon = match call.status {
            ToolStatus::Running => "◌",
            ToolStatus::Succeeded => "✓",
            ToolStatus::Failed => "!",
        };
        let mut tool = div().w_full().child(
            div()
                .id(SharedString::from(format!("tool-call-{}", call.id)))
                .min_h(px(30.))
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .text_color(rgb(0xaeb1b5))
                .hover(|style| style.text_color(rgb(0xd6d7d9)))
                .on_click(cx.listener(move |shell, _, _, cx| {
                    if !shell.expanded_tool_calls.remove(&call_id) {
                        shell.expanded_tool_calls.insert(call_id.clone());
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_color(status_color)
                        .child(status_icon),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(truncate(&call.label(), 110)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(rgb(0x696d73))
                        .child(if expanded { "Hide" } else { "Details" }),
                ),
        );

        if expanded {
            tool = tool.child(self.render_tool_details(call, window, cx));
        }
        tool.relative()
            .with_animation(
                SharedString::from(format!("tool-call-reveal-{}", call.id)),
                transcript_reveal_animation(),
                |tool, delta| tool.top(px(2.) - delta * px(2.)).opacity(delta),
            )
            .into_any_element()
    }

    fn render_tool_details(
        &self,
        call: &ToolCallView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut details = div()
            .ml_6()
            .mb_2()
            .p_3()
            .rounded_lg()
            .bg(rgb(0x171a1f))
            .border_1()
            .border_color(rgb(0x292d33))
            .flex()
            .flex_col()
            .gap_3()
            .child(tool_detail_block("Invocation", call.invocation_text()));

        let subagents = call.subagent_runs();
        if !subagents.is_empty() {
            for (index, run) in subagents.into_iter().enumerate() {
                let icon = match run.status {
                    ToolStatus::Running => "◌",
                    ToolStatus::Succeeded => "✓",
                    ToolStatus::Failed => "!",
                };
                details = details.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_color(rgb(0xbec1c6))
                                .child(icon)
                                .child(run.agent),
                        )
                        .when(!run.task.is_empty(), |item| {
                            item.child(div().text_xs().text_color(rgb(0x85898f)).child(run.task))
                        })
                        .when_some(run.output, |item, output| {
                            item.child(
                                TextView::markdown(
                                    SharedString::from(format!(
                                        "subagent-output-{}-{index}",
                                        call.id
                                    )),
                                    output,
                                    window,
                                    cx,
                                )
                                .style(conversation_markdown_style(cx))
                                .selectable(true)
                                .w_full(),
                            )
                        }),
                );
            }
        } else if let Some(output) = call.output_text() {
            details = details.child(tool_detail_block("Output", output));
        }

        details
            .relative()
            .with_animation(
                SharedString::from(format!("tool-details-reveal-{}", call.id)),
                transcript_reveal_animation(),
                |details, delta| details.top(px(3.) - delta * px(3.)).opacity(delta),
            )
            .into_any_element()
    }

    fn render_pending_images(&self, cx: &mut Context<Self>) -> Div {
        div()
            .w_full()
            .flex()
            .flex_wrap()
            .gap_2()
            .children(self.pending_images.iter().map(|pending| {
                let image_id = pending.id;
                div()
                    .id(("pending-image", image_id as usize))
                    .relative()
                    .size(px(48.))
                    .overflow_hidden()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(0x3a3e45))
                    .bg(rgb(0x17191d))
                    .child(render_image(&pending.image))
                    .child(
                        div()
                            .id(("remove-pending-image", image_id as usize))
                            .absolute()
                            .top(px(3.))
                            .right(px(3.))
                            .size(px(18.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(rgba(0x111318dd))
                            .text_xs()
                            .text_color(rgb(0xd6d7d9))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x2d3036)))
                            .child("×")
                            .on_click(cx.listener(move |shell, _, _, cx| {
                                shell.remove_pending_image(image_id, cx);
                            })),
                    )
            }))
    }

    fn render_composer_suggestions(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.composer_suggestions.is_empty() {
            return None;
        }
        let visible = composer_suggestion_window(
            self.composer_suggestions.len(),
            self.selected_composer_suggestion,
        );
        let mut menu = div()
            .id("composer-completion-menu")
            .debug_selector(|| "composer-completion-menu".to_owned())
            .absolute()
            .left(px(0.))
            .bottom(relative(1.))
            .mb_1()
            .w(px(420.))
            .max_w_full()
            .p_1()
            .rounded_lg()
            .border_1()
            .border_color(rgb(0x30343a))
            .bg(rgb(0x111318))
            .shadow_lg();
        for index in visible {
            let suggestion = &self.composer_suggestions[index];
            let selected = index == self.selected_composer_suggestion;
            let detail = suggestion.detail.clone();
            menu = menu.child(
                div()
                    .id(("composer-completion", index))
                    .w_full()
                    .h(px(28.))
                    .overflow_hidden()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |row| row.bg(rgb(0x2d3038)))
                    .hover(|row| row.bg(rgb(0x252830)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(rgb(0xe7eaf0))
                            .child(suggestion.label.clone()),
                    )
                    .when_some(detail, |row, detail| {
                        row.child(
                            div()
                                .flex_none()
                                .min_w_0()
                                .max_w(px(210.))
                                .truncate()
                                .text_sm()
                                .text_color(rgb(0x8b9098))
                                .child(detail),
                        )
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |shell, _, window, cx| {
                            shell.accept_composer_suggestion_at(index, window, cx);
                            cx.stop_propagation();
                        }),
                    ),
            );
        }
        Some(menu.into_any_element())
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> Div {
        let selected_runtime_state = self
            .selected_session_id
            .map(|session_id| self.session_runtime_state(session_id))
            .unwrap_or_default();
        let selected_request_state = self
            .selected_session_id
            .map(|session_id| self.session_request_state(session_id))
            .unwrap_or_default();
        let active_session_id = self
            .selected_session_id
            .filter(|_| !self.creating_new_session && selected_runtime_state.has_active_turn());
        let disabled = (self.creating_new_session
            && self.new_session_request_state != SessionRequestState::Idle)
            || self.selected_session_id.is_some_and(|session_id| {
                self.loading_conversations.contains(&session_id)
                    || !self.session_followers.contains_key(&session_id)
                    || self.session_request_state(session_id) != SessionRequestState::Idle
            });
        let send = div()
            .id("send-prompt")
            .size(px(34.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_lg()
            .text_base()
            .when(disabled, |style| {
                style.bg(rgb(0x303238)).text_color(rgb(0x777a80))
            })
            .when(!disabled, |style| {
                style
                    .bg(rgb(0xe7eaf0))
                    .text_color(rgb(0x17191d))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(0xffffff)))
            })
            .child("↑")
            .on_click(cx.listener(|shell, _, window, cx| {
                shell.submit_prompt(window, cx);
            }));
        let action = div().flex().items_center().gap_2().child(send).when_some(
            active_session_id,
            |actions, _session_id| {
                let cancel_enabled = selected_request_state == SessionRequestState::Idle;
                actions.child(
                    div()
                        .id("stop-turn")
                        .size(px(34.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_lg()
                        .text_xs()
                        .when(cancel_enabled, |style| {
                            style
                                .bg(rgb(0xe7eaf0))
                                .text_color(rgb(0x17191d))
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(0xffffff)))
                        })
                        .when(!cancel_enabled, |style| {
                            style.bg(rgb(0x303238)).text_color(rgb(0x777a80))
                        })
                        .child("■")
                        .on_click(cx.listener(|shell, _, _, cx| {
                            shell.cancel_turn(cx);
                        })),
                )
            },
        );
        div()
            .w_full()
            .px_8()
            .pb_6()
            .child(
                div()
                    .w_full()
                    .max_w(px(760.))
                    .mx_auto()
                    .relative()
                    .min_h(px(52.))
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded_xl()
                    .border_1()
                    .border_color(rgb(0x30343a))
                    .bg(rgba(0x1d2025f2))
                    .drag_over::<ExternalPaths>(|style, _, _, _| {
                        style.border_color(rgb(0x8f96ff)).bg(rgba(0x252a3bf2))
                    })
                    .on_drop(cx.listener(|shell, paths: &ExternalPaths, _, cx| {
                        shell.attach_dropped_images(paths.paths(), cx);
                    }))
                    .when(!self.pending_images.is_empty(), |composer| {
                        composer.child(self.render_pending_images(cx))
                    })
                    .when_some(self.render_composer_suggestions(cx), |composer, menu| {
                        composer.child(menu)
                    })
                    .child(
                        div()
                            .w_full()
                            .h(px(36.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .pl_1()
                            .child(
                                Input::new(&self.composer)
                                    .text_size(px(CHAT_FONT_SIZE))
                                    .appearance(false)
                                    .bordered(false)
                                    .focus_bordered(false)
                                    .disabled(disabled)
                                    .flex_1(),
                            )
                            .child(action),
                    ),
            )
            .when_some(self.action_error.clone(), |composer, error| {
                composer.child(
                    div()
                        .w_full()
                        .max_w(px(760.))
                        .mx_auto()
                        .pt_2()
                        .text_xs()
                        .text_color(rgb(0xf29b9b))
                        .child(truncate(&error, 180)),
                )
            })
            .on_action(cx.listener(|shell, _: &input::MoveUp, _, cx| {
                shell.move_composer_suggestion(-1, cx);
            }))
            .on_action(cx.listener(|shell, _: &input::MoveDown, _, cx| {
                shell.move_composer_suggestion(1, cx);
            }))
            .on_action(cx.listener(|shell, _: &input::Escape, _, cx| {
                if shell.composer_suggestions.is_empty() {
                    cx.propagate();
                } else {
                    shell.clear_composer_suggestions(cx);
                }
            }))
    }
}

impl Render for DesktopShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_composer_completion(cx);
        div()
            .size_full()
            .relative()
            .flex()
            .bg(rgba(0x00000000))
            .font_family("Inter Variable")
            .text_color(rgb(0xe7eaf0))
            .child(
                h_resizable("desktop-panels")
                    .child(
                        resizable_panel()
                            .size(px(SIDEBAR_WIDTH))
                            .size_range(px(SIDEBAR_MIN_WIDTH)..px(SIDEBAR_MAX_WIDTH))
                            .child(self.render_sidebar(cx)),
                    )
                    .child(resizable_panel().child(self.render_main_panel(window, cx))),
            )
            .when(self.workspace_modal_open, |root| {
                root.child(self.render_workspace_modal(cx))
            })
    }
}

fn composer_suggestion_window(total: usize, selected: usize) -> Range<usize> {
    let visible = total.min(MAX_VISIBLE_COMPOSER_COMPLETIONS);
    let start = selected
        .saturating_sub(visible / 2)
        .min(total.saturating_sub(visible));
    start..start + visible
}

fn render_workspace_folder_icon(
    workspace_id: WorkspaceId,
    collapsed: bool,
    transition_version: Option<u64>,
) -> gpui::AnyElement {
    let target_openness = if collapsed { 0. } else { 1. };
    let Some(transition_version) = transition_version else {
        return render_workspace_folder_drawing(target_openness);
    };

    div()
        .size_4()
        .flex_none()
        .relative()
        .with_animation(
            SharedString::from(format!(
                "workspace-folder-{workspace_id}-{transition_version}"
            )),
            Animation::new(WORKSPACE_FOLDER_ANIMATION_DURATION).with_easing(ease_out_quint()),
            move |folder, progress| {
                let openness = if collapsed { 1. - progress } else { progress };
                folder.child(render_workspace_folder_drawing(openness))
            },
        )
        .into_any_element()
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct WorkspaceFolderGeometry {
    back_left_end: (f32, f32),
    back_right_end: (f32, f32),
    top_left: (f32, f32),
    top_right: (f32, f32),
    bottom_right: (f32, f32),
    bottom_left: (f32, f32),
}

fn workspace_folder_geometry(openness: f32) -> WorkspaceFolderGeometry {
    let openness = openness.clamp(0., 1.);
    WorkspaceFolderGeometry {
        back_left_end: interpolate_point((3., 17.5), (3., 7.), openness),
        back_right_end: interpolate_point((21., 17.5), (21., 10.), openness),
        // The flap starts at the top of the closed folder and travels down and
        // outward. Starting it at the bottom makes the flap appear to grow up.
        top_left: interpolate_point((3., 8.5), (4.5, 10.), openness),
        top_right: interpolate_point((21., 8.5), (21.5, 10.), openness),
        bottom_right: interpolate_point((21., 17.5), (18.5, 19.), openness),
        bottom_left: interpolate_point((3., 17.5), (3.5, 19.), openness),
    }
}

fn interpolate_point(from: (f32, f32), to: (f32, f32), progress: f32) -> (f32, f32) {
    (
        from.0 + (to.0 - from.0) * progress,
        from.1 + (to.1 - from.1) * progress,
    )
}

fn render_workspace_folder_drawing(openness: f32) -> gpui::AnyElement {
    let geometry = workspace_folder_geometry(openness);
    canvas(
        move |bounds, _, _| {
            let scale = f32::from(bounds.size.width).min(f32::from(bounds.size.height)) / 24.;
            let stroke_width = px(2. * scale);
            let position = |(x, y): (f32, f32)| {
                point(
                    bounds.origin.x + px(x * scale),
                    bounds.origin.y + px(y * scale),
                )
            };

            let mut back = PathBuilder::stroke(stroke_width);
            back.move_to(position(geometry.back_left_end));
            back.line_to(position((3., 6.5)));
            back.curve_to(position((5.5, 4.)), position((3., 4.)));
            back.line_to(position((10., 4.)));
            back.line_to(position((12., 6.)));
            back.line_to(position((18.5, 6.)));
            back.curve_to(position((21., 8.5)), position((21., 6.)));
            back.line_to(position(geometry.back_right_end));

            let mut front = PathBuilder::stroke(stroke_width);
            front.move_to(position(geometry.top_left));
            front.line_to(position(geometry.bottom_left));
            front.line_to(position(geometry.bottom_right));
            front.line_to(position(geometry.top_right));

            let mut opening = PathBuilder::stroke(stroke_width);
            opening.move_to(position(geometry.top_left));
            opening.line_to(position(geometry.top_right));

            (back.build(), front.build(), opening.build())
        },
        move |_, (back, front, opening), window, _| {
            let color = Hsla::from(rgb(0xb8bbc0));
            if let Ok(back) = back {
                window.paint_path(back, color);
            }
            if let Ok(front) = front {
                window.paint_path(front, color);
            }
            if let Ok(opening) = opening {
                window.paint_path(opening, color.opacity(openness));
            }
        },
    )
    .size_4()
    .into_any_element()
}

fn short_id(id: SessionId) -> String {
    short_uuid(&id.to_string())
}

fn session_follow_reconnect_delay(attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(4);
    SESSION_FOLLOW_RECONNECT_INITIAL_DELAY * (1_u32 << exponent)
}

fn session_response_matches_request(
    current_state: SessionRequestState,
    command_id: Option<&str>,
    expected_state: SessionRequestState,
    response_id: Option<&str>,
) -> bool {
    current_state == expected_state && command_id.is_some() && command_id == response_id
}

fn summarize_attachment_warnings(warnings: &[String]) -> String {
    match warnings {
        [] => String::new(),
        [warning] => warning.clone(),
        [first, ..] => format!(
            "{first} {} additional attachments could not be loaded.",
            warnings.len() - 1
        ),
    }
}

fn session_workspace_ids(session: &SessionDescriptor) -> (WorkspaceId, DirectoryId) {
    (
        session.workspace.workspace_id,
        session.workspace.working_directory_id,
    )
}

fn session_workspace_id(session: &SessionDescriptor) -> WorkspaceId {
    session.workspace.workspace_id
}

fn new_session_target(
    requested_target: Option<(WorkspaceId, DirectoryId)>,
    selected_session_target: Option<(WorkspaceId, DirectoryId)>,
) -> Option<(WorkspaceId, DirectoryId)> {
    requested_target.or(selected_session_target)
}

fn desktop_client_options() -> AetherflowClientOptions {
    let mut options = AetherflowClientOptions::default();
    if let Ok(endpoint) = std::env::var("RIVET_ENDPOINT") {
        options.endpoint = endpoint;
    }
    if let Ok(endpoint) = std::env::var("AETHERFLOW_ATTACHMENT_ENDPOINT") {
        options.attachment_endpoint = endpoint;
    }
    if let Ok(token) = std::env::var("RIVET_TOKEN") {
        options.token = token;
    }
    if let Ok(namespace) = std::env::var("RIVET_NAMESPACE") {
        options.namespace = namespace;
    }
    if let Ok(pool) = std::env::var("RIVET_POOL_NAME") {
        options.pool = pool;
    }
    options
}

fn session_title(session: &SessionDescriptor) -> String {
    session
        .title
        .clone()
        .unwrap_or_else(|| format!("Session {}", short_id(session.id)))
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

fn relative_time(timestamp_ms: u64, now_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(timestamp_ms) / 1_000;
    match seconds {
        0..=59 => "now".to_owned(),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        86_400..=604_799 => format!("{}d", seconds / 86_400),
        _ => format!("{}w", seconds / 604_800),
    }
}

fn short_uuid(id: &str) -> String {
    id.chars().take(8).collect()
}

fn truncate(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn selection_after_refresh(
    current: Option<SessionId>,
    sessions: &[SessionDescriptor],
) -> Option<SessionId> {
    current
        .filter(|selected| sessions.iter().any(|session| session.id == *selected))
        .or_else(|| sessions.first().map(|session| session.id))
}

fn archive_target_session_id(
    selected_session_id: Option<SessionId>,
    sessions: &[SessionDescriptor],
) -> Option<SessionId> {
    let selected_session_id = selected_session_id?;
    sessions
        .iter()
        .find(|session| session.id == selected_session_id && !session.archived)
        .map(|session| session.id)
}

fn runtime_state_from_events(events: &[SessionEvent]) -> SessionRuntimeState {
    let mut state = SessionRuntimeState::default();
    for event in events {
        apply_runtime_event(&mut state, event);
    }
    state
}

fn runtime_state_from_events_after(
    events: &[SessionEvent],
    after_sequence: u64,
) -> SessionRuntimeState {
    let mut state = SessionRuntimeState::default();
    for event in events
        .iter()
        .filter(|event| event.sequence > after_sequence)
    {
        apply_runtime_event(&mut state, event);
    }
    state
}

fn apply_runtime_event(state: &mut SessionRuntimeState, event: &SessionEvent) {
    match &event.payload {
        SessionEventPayload::Stopped { .. } => {
            state.turn_phase = SessionTurnPhase::Settled;
            state.steering_queue.clear();
            state.follow_up_queue.clear();
        }
        SessionEventPayload::Pi { message } => match message.event() {
            PiEvent::AgentStart => state.turn_phase = SessionTurnPhase::Active,
            PiEvent::AgentEnd(_) => {}
            PiEvent::AgentSettled => {
                state.turn_phase = SessionTurnPhase::Settled;
                state.steering_queue.clear();
                state.follow_up_queue.clear();
            }
            PiEvent::QueueUpdate(update) => {
                state.steering_queue.clone_from(&update.steering);
                state.follow_up_queue.clone_from(&update.follow_up);
            }
            _ => {}
        },
    }
}

fn session_sidebar_indicator(
    selected: bool,
    runtime_state: &SessionRuntimeState,
    request_state: SessionRequestState,
    requires_attention: bool,
) -> SessionSidebarIndicator {
    if runtime_state.has_active_turn() || request_state != SessionRequestState::Idle {
        SessionSidebarIndicator::Working
    } else if !selected && requires_attention {
        SessionSidebarIndicator::Attention
    } else {
        SessionSidebarIndicator::None
    }
}

fn session_event_requests_sidebar_attention(
    selected_session_id: Option<SessionId>,
    event: &SessionEvent,
) -> bool {
    if selected_session_id == Some(event.session_id) {
        return false;
    }
    match &event.payload {
        SessionEventPayload::Stopped { .. } => true,
        SessionEventPayload::Pi { message } => matches!(message.event(), PiEvent::AgentSettled),
    }
}

fn render_session_working_indicator(session_id: SessionId) -> gpui::AnyElement {
    div()
        .size(px(14.))
        .flex_none()
        .relative()
        .with_animation(
            SharedString::from(format!("session-working-{session_id}")),
            Animation::new(SESSION_WORKING_INDICATOR_DURATION).repeat(),
            |indicator, progress| {
                let dot = |left: f32, index: usize| {
                    let phase = progress * std::f32::consts::TAU - index as f32 * 1.25;
                    let opacity = 0.25 + 0.75 * (phase.sin() * 0.5 + 0.5);
                    div()
                        .absolute()
                        .left(px(left))
                        .top(px(5.5))
                        .size(px(3.))
                        .rounded_full()
                        .bg(rgb(0x8f96d9))
                        .opacity(opacity)
                };
                indicator
                    .child(dot(0., 0))
                    .child(dot(5., 1))
                    .child(dot(10., 2))
            },
        )
        .into_any_element()
}

fn render_session_attention_pip() -> gpui::AnyElement {
    div()
        .size(px(7.))
        .flex_none()
        .rounded_full()
        .bg(rgb(0x8f96ff))
        .into_any_element()
}

fn reconcile_replayed_request_state(
    request_state: SessionRequestState,
    turn_phase: SessionTurnPhase,
) -> SessionRequestState {
    if request_state == SessionRequestState::Submitting && turn_phase != SessionTurnPhase::Unknown {
        SessionRequestState::Idle
    } else {
        request_state
    }
}

fn should_replace_conversation_from_replay(
    has_cached_conversation: bool,
    replay_is_empty: bool,
    has_pending_prompt: bool,
    replay_confirms_submission: bool,
) -> bool {
    if !has_cached_conversation {
        return true;
    }
    if has_pending_prompt && !replay_confirms_submission {
        return false;
    }
    !replay_is_empty
}

fn optimistic_prompt_message(items: &[ConversationItem]) -> Option<&ConversationMessage> {
    let [
        ..,
        ConversationItem::Message(user),
        ConversationItem::Message(placeholder),
    ] = items
    else {
        return None;
    };
    (user.role == ConversationRole::User
        && placeholder.role == ConversationRole::Assistant
        && placeholder.text.is_empty()
        && placeholder.images.is_empty())
    .then_some(user)
}

fn replay_contains_completed_user_after(
    events: &[SessionEvent],
    after_sequence: u64,
    expected: &ConversationMessage,
) -> bool {
    events.iter().any(|event| {
        event.sequence > after_sequence
            && matches!(
                &event.payload,
                SessionEventPayload::Pi { message }
                    if completed_user_message(message.event()).as_ref() == Some(expected)
            )
    })
}

fn should_retain_session_follower(
    is_selected: bool,
    runtime_state: &SessionRuntimeState,
    request_state: SessionRequestState,
) -> bool {
    is_selected || runtime_state.has_active_turn() || request_state != SessionRequestState::Idle
}

fn cancel_session_follower(
    followers: &mut HashMap<SessionId, SessionFollowerHandle>,
    session_id: SessionId,
) {
    if let Some(follower) = followers.remove(&session_id) {
        let _ = follower.cancel.send(());
    }
}

fn session_follower_is_current(
    followers: &HashMap<SessionId, SessionFollowerHandle>,
    session_id: SessionId,
    generation: u64,
) -> bool {
    followers
        .get(&session_id)
        .is_some_and(|follower| follower.generation == generation)
}

fn reconcile_pending_prompt_message(
    pending_messages: &mut HashMap<SessionId, PendingUserMessage>,
    session_id: SessionId,
    completed_sequence: u64,
    completed: &ConversationMessage,
) {
    let matches = pending_messages.get(&session_id).is_some_and(|pending| {
        completed_sequence > pending.after_sequence && &pending.message == completed
    });
    if matches {
        pending_messages.remove(&session_id);
    }
}

fn reconcile_pending_steering_message(
    pending_messages: &mut HashMap<SessionId, VecDeque<PendingUserMessage>>,
    session_id: SessionId,
    completed_sequence: u64,
    completed: &ConversationMessage,
) {
    let Some(messages) = pending_messages.get_mut(&session_id) else {
        return;
    };
    if let Some(index) = messages.iter().position(|pending| {
        completed_sequence > pending.after_sequence && &pending.message == completed
    }) {
        messages.remove(index);
    }
    if messages.is_empty() {
        pending_messages.remove(&session_id);
    }
}

fn reconcile_pending_steering_from_replay(
    pending_messages: &mut HashMap<SessionId, VecDeque<PendingUserMessage>>,
    session_id: SessionId,
    events: &[SessionEvent],
    turn_phase: SessionTurnPhase,
) {
    for event in events {
        if let SessionEventPayload::Pi { message } = &event.payload
            && let Some(completed) = completed_user_message(message.event())
        {
            reconcile_pending_steering_message(
                pending_messages,
                session_id,
                event.sequence,
                &completed,
            );
        }
    }
    if turn_phase == SessionTurnPhase::Settled {
        pending_messages.remove(&session_id);
    }
}

fn discard_latest_pending_steering(
    pending_messages: &mut HashMap<SessionId, VecDeque<PendingUserMessage>>,
    session_id: SessionId,
) {
    let Some(messages) = pending_messages.get_mut(&session_id) else {
        return;
    };
    messages.pop_back();
    if messages.is_empty() {
        pending_messages.remove(&session_id);
    }
}

fn turn_messages(user: ConversationMessage) -> [ConversationItem; 2] {
    [
        ConversationItem::Message(user),
        ConversationItem::Message(ConversationMessage {
            role: ConversationRole::Assistant,
            text: String::new(),
            images: Vec::new(),
        }),
    ]
}

fn should_render_conversation_item(
    item: &ConversationItem,
    index: usize,
    item_count: usize,
    session_has_active_turn: bool,
) -> bool {
    let is_empty_assistant = matches!(
        item,
        ConversationItem::Message(ConversationMessage {
            role: ConversationRole::Assistant,
            text,
            images,
        }) if text.is_empty() && images.is_empty()
    );
    !is_empty_assistant || (session_has_active_turn && index.checked_add(1) == Some(item_count))
}

fn is_tool_event(event: &PiEvent) -> bool {
    matches!(
        event,
        PiEvent::ToolExecutionStart(_)
            | PiEvent::ToolExecutionUpdate(_)
            | PiEvent::ToolExecutionEnd(_)
    )
}

fn tool_detail_block(label: &'static str, text: String) -> Div {
    let text = truncate_lines(&text, 24);
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_xs().text_color(rgb(0x696d73)).child(label))
        .child(
            div()
                .w_full()
                .p_2()
                .rounded_md()
                .bg(rgb(0x111419))
                .font_family("SF Mono")
                .text_xs()
                .text_color(rgb(0xaeb1b5))
                .child(text),
        )
}

fn truncate_lines(value: &str, max_lines: usize) -> String {
    let mut lines = value.lines();
    let visible = lines
        .by_ref()
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n");
    let hidden = lines.count();
    if hidden == 0 {
        visible
    } else {
        format!("{visible}\n… {hidden} more lines")
    }
}

fn load_conversation_image(path: &Path) -> Result<ConversationImage, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("{} is not an image file.", path.display()));
    }
    if metadata.len() > MAX_IMAGE_FILE_BYTES {
        return Err(format!(
            "{} is larger than 25 MB.",
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
        ));
    }

    let bytes = std::fs::read(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    let format = image::guess_format(&bytes)
        .map_err(|_| format!("{} is not a supported image.", path.display()))?;
    let mime_type = match format {
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::Gif => "image/gif",
        image::ImageFormat::WebP => "image/webp",
        _ => return Err(format!("{} is not a supported image.", path.display())),
    };
    let decoded = image::load_from_memory_with_format(&bytes, format)
        .map_err(|error| format!("Could not decode {}: {error}", path.display()))?;
    let (data, mime_type) =
        if decoded.width() > MAX_IMAGE_DIMENSION || decoded.height() > MAX_IMAGE_DIMENSION {
            let resized = decoded.thumbnail(MAX_IMAGE_DIMENSION, MAX_IMAGE_DIMENSION);
            let output_format = if format == image::ImageFormat::Jpeg {
                image::ImageFormat::Jpeg
            } else {
                image::ImageFormat::Png
            };
            let mut encoded = Cursor::new(Vec::new());
            resized
                .write_to(&mut encoded, output_format)
                .map_err(|error| format!("Could not resize {}: {error}", path.display()))?;
            (
                encoded.into_inner(),
                if output_format == image::ImageFormat::Jpeg {
                    "image/jpeg"
                } else {
                    "image/png"
                },
            )
        } else {
            (bytes, mime_type)
        };
    if data.len() > MAX_PROCESSED_IMAGE_BYTES {
        return Err(format!(
            "{} is still larger than 8 MB after processing.",
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
        ));
    }

    ConversationImage::new(mime_type, data)
        .ok_or_else(|| format!("{} is not a supported image.", path.display()))
}

fn render_image(image: &ConversationImage) -> gpui::AnyElement {
    img(image.image.clone())
        .w_full()
        .h_full()
        .object_fit(ObjectFit::Cover)
        .into_any_element()
}

fn render_conversation_images(images: &[ConversationImage], key: String) -> gpui::AnyElement {
    div()
        .id(SharedString::from(format!("conversation-images-{key}")))
        .flex()
        .flex_wrap()
        .gap_2()
        .children(images.iter().enumerate().map(|(index, image)| {
            div()
                .id((SharedString::from(key.clone()), index))
                .w(px(180.))
                .h(px(128.))
                .overflow_hidden()
                .rounded_lg()
                .bg(rgb(0x17191d))
                .child(render_image(image))
        }))
        .into_any_element()
}

fn conversation_markdown_style(cx: &App) -> TextViewStyle {
    let theme = gpui_component::Theme::global(cx);
    let mut style = TextViewStyle::default().paragraph_gap(gpui::rems(0.75));
    style.heading_base_font_size = px(CHAT_FONT_SIZE);
    style.highlight_theme = theme.highlight_theme.clone();
    style.is_dark = theme.is_dark();
    style
}

fn render_agent_blob(session_id: SessionId, transition: AgentBlobTransition) -> gpui::AnyElement {
    div()
        .size(px(AGENT_BLOB_SIZE))
        .flex_none()
        .relative()
        .overflow_hidden()
        .with_animation(
            SharedString::from(format!("agent-blob-{session_id}")),
            Animation::new(AGENT_BLOB_LOOP_DURATION).repeat(),
            move |blob, progress| {
                let time = progress * AGENT_BLOB_LOOP_DURATION.as_secs_f32();
                let transition_progress = agent_blob_transition_progress(
                    transition.started_at.elapsed(),
                    AGENT_BLOB_TRANSITION_DURATION,
                );
                let pose = interpolate_agent_blob_pose(
                    agent_blob_pose(transition.from, time),
                    agent_blob_pose(transition.to, time),
                    transition_progress,
                );
                blob.child(render_agent_blob_frame(pose))
            },
        )
        .into_any_element()
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AgentBlobPose {
    outline: [(f32, f32); 10],
    left_eye: (f32, f32),
    right_eye: (f32, f32),
    left_eye_size: (f32, f32),
    right_eye_size: (f32, f32),
    mouth: (f32, f32, f32, f32),
}

fn agent_blob_pose(state: AgentBlobState, time: f32) -> AgentBlobPose {
    let slow = (time * 2.1).sin();
    let quick = (time * 5.4).sin();
    match state {
        AgentBlobState::Idle => {
            let breath = (time * 1.25).sin();
            let eye_openness = idle_blink_openness(time);
            let gaze = idle_gaze_offset(time);
            let eye_size = (2.5 + (1. - eye_openness) * 0.5, 3.4 * eye_openness);
            AgentBlobPose {
                outline: [
                    (12., 1.2 + breath * 0.55),
                    (15.1 + breath * 0.15, 6.5 + breath * 0.2),
                    (21.8 - breath * 0.35, 5.6),
                    (18.1 - breath * 0.2, 11.5),
                    (22.2 - breath * 0.4, 18.2),
                    (14.5, 16.8 - breath * 0.3),
                    (9.2, 22.2 - breath * 0.55),
                    (7.7 + breath * 0.2, 15.4),
                    (1.8 + breath * 0.35, 11.5),
                    (7.6 + breath * 0.2, 8.6),
                ],
                left_eye: (9.1 + gaze.0, 10.4 + gaze.1),
                right_eye: (15.1 + gaze.0, 10.4 + gaze.1),
                left_eye_size: eye_size,
                right_eye_size: eye_size,
                mouth: (10.4, 14.3 + breath * 0.12, 3.3, 1.2),
            }
        }
        AgentBlobState::Thinking => {
            let pondering = (time * 0.95).sin();
            let gaze = (0.45 + pondering * 0.4, -0.45 + pondering * 0.15);
            AgentBlobPose {
                outline: [
                    (13.5 + slow * 1.2, 0.8),
                    (15.8, 6.8),
                    (22.6, 6.),
                    (18.4, 11.3),
                    (21.1, 18.8),
                    (14., 17.2),
                    (8.4, 22.7),
                    (7.5, 15.3),
                    (2., 12.7),
                    (8.1 - slow * 0.8, 8.2),
                ],
                left_eye: (9.8 + gaze.0, 9.3 + gaze.1),
                right_eye: (15.6 + gaze.0, 8.5 + gaze.1),
                left_eye_size: (2.3, 2.55 + (pondering + 1.) * 0.35),
                right_eye_size: (2.3, 3.25 - (pondering + 1.) * 0.35),
                mouth: (11.3 + pondering * 0.25, 14.1, 3., 1.2),
            }
        }
        AgentBlobState::Working => {
            let scan = (time * 3.1).sin();
            AgentBlobPose {
                outline: [
                    (12. + quick * 0.8, 2.2),
                    (15.6, 7.),
                    (23., 7. + quick * 1.3),
                    (18.7, 11.8),
                    (22. + quick * 1.1, 18.),
                    (14.2, 17.),
                    (8., 22. - quick * 0.9),
                    (7., 15.),
                    (1.4 - quick * 1.1, 12.),
                    (7.4, 8.),
                ],
                left_eye: (8.9 + scan * 0.65, 10.7),
                right_eye: (15.2 + scan * 0.65, 10.7),
                left_eye_size: (3., 1.45 + scan.max(0.) * 0.35),
                right_eye_size: (3., 1.45 + (-scan).max(0.) * 0.35),
                mouth: (10.1, 14.2 + quick * 0.12, 4., 1.2),
            }
        }
        AgentBlobState::Responding => {
            let cadence = (quick + 1.) * 0.5;
            let gaze = (time * 1.7).sin() * 0.25;
            AgentBlobPose {
                outline: [
                    (12., 1.4 - slow * 0.8),
                    (15.2, 6.6),
                    (22.3, 5.8 + slow * 0.8),
                    (18.3, 11.4),
                    (22.4, 18.6),
                    (14.4, 16.8),
                    (9., 22.8 + slow * 0.75),
                    (7.5, 15.4),
                    (1.4, 11.4 - slow * 0.8),
                    (7.7, 8.4),
                ],
                left_eye: (9. + gaze, 10.1),
                right_eye: (15.1 + gaze, 10.1),
                left_eye_size: (2.5, 3.2 + cadence * 0.45),
                right_eye_size: (2.5, 3.65 - cadence * 0.35),
                mouth: (10.7, 13.1, 2.7, 2.8 + cadence * 1.3),
            }
        }
        AgentBlobState::Error => AgentBlobPose {
            outline: [
                (12., 3.2),
                (15.2, 7.4),
                (21.4, 7.8),
                (18., 12.3),
                (20.7, 20.4),
                (14., 18.),
                (8.4, 23.),
                (7.1, 16.4),
                (2.1, 14.2),
                (7.5, 9.4),
            ],
            left_eye: (8.9, 11.),
            right_eye: (15.2, 11.),
            left_eye_size: (3.2, 1.25),
            right_eye_size: (2.6, 1.55),
            mouth: (11., 14.2, 2.2, 3.),
        },
    }
}

fn idle_blink_openness(time: f32) -> f32 {
    let phase = time.rem_euclid(5.6);
    if phase < 5.32 {
        return 1.;
    }

    let progress = (phase - 5.32) / 0.28;
    1. - (progress * std::f32::consts::PI).sin() * 0.82
}

fn idle_gaze_offset(time: f32) -> (f32, f32) {
    let phase = time.rem_euclid(9.);
    match phase {
        phase if phase < 2.4 => (0., 0.),
        phase if phase < 2.65 => {
            interpolate_point((0., 0.), (-0.75, 0.15), smooth_step((phase - 2.4) / 0.25))
        }
        phase if phase < 5. => (-0.75, 0.15),
        phase if phase < 5.25 => interpolate_point(
            (-0.75, 0.15),
            (0.65, -0.45),
            smooth_step((phase - 5.) / 0.25),
        ),
        phase if phase < 7.8 => (0.65, -0.45),
        phase if phase < 8.1 => {
            interpolate_point((0.65, -0.45), (0., 0.), smooth_step((phase - 7.8) / 0.3))
        }
        _ => (0., 0.),
    }
}

fn interpolate_agent_blob_pose(
    from: AgentBlobPose,
    to: AgentBlobPose,
    progress: f32,
) -> AgentBlobPose {
    AgentBlobPose {
        outline: std::array::from_fn(|index| {
            interpolate_point(from.outline[index], to.outline[index], progress)
        }),
        left_eye: interpolate_point(from.left_eye, to.left_eye, progress),
        right_eye: interpolate_point(from.right_eye, to.right_eye, progress),
        left_eye_size: interpolate_point(from.left_eye_size, to.left_eye_size, progress),
        right_eye_size: interpolate_point(from.right_eye_size, to.right_eye_size, progress),
        mouth: (
            interpolate_value(from.mouth.0, to.mouth.0, progress),
            interpolate_value(from.mouth.1, to.mouth.1, progress),
            interpolate_value(from.mouth.2, to.mouth.2, progress),
            interpolate_value(from.mouth.3, to.mouth.3, progress),
        ),
    }
}

fn agent_blob_transition_progress(elapsed: Duration, duration: Duration) -> f32 {
    let progress = (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0., 1.);
    smooth_step(progress)
}

fn smooth_step(progress: f32) -> f32 {
    let progress = progress.clamp(0., 1.);
    progress * progress * (3. - 2. * progress)
}

fn interpolate_value(from: f32, to: f32, progress: f32) -> f32 {
    from + (to - from) * progress
}

fn render_agent_blob_frame(pose: AgentBlobPose) -> gpui::AnyElement {
    let scale = AGENT_BLOB_SIZE / 24.;
    let eye = |position: (f32, f32), size: (f32, f32)| {
        div()
            .absolute()
            .left(px((position.0 - size.0 / 2.) * scale))
            .top(px((position.1 - size.1 / 2.) * scale))
            .w(px(size.0 * scale))
            .h(px(size.1 * scale))
            .rounded_full()
            .bg(rgb(0xf1ecdf))
    };

    div()
        .size(px(AGENT_BLOB_SIZE))
        .relative()
        .child(
            canvas(
                move |bounds, _, _| {
                    let position = |(x, y): (f32, f32)| {
                        point(
                            bounds.origin.x + px(x * scale),
                            bounds.origin.y + px(y * scale),
                        )
                    };
                    let build_path = |mut path: PathBuilder| {
                        path.move_to(position(midpoint(pose.outline[7], pose.outline[0])));
                        for index in 0..pose.outline.len() {
                            let current = pose.outline[index];
                            let next = pose.outline[(index + 1) % pose.outline.len()];
                            path.curve_to(position(midpoint(current, next)), position(current));
                        }
                        path.close();
                        path.build()
                    };
                    (
                        build_path(PathBuilder::fill()),
                        build_path(PathBuilder::stroke(px(1.1 * scale))),
                    )
                },
                |_, (fill, outline), window, _| {
                    if let Ok(fill) = fill {
                        window.paint_path(fill, Hsla::from(rgb(0x686dc2)));
                    }
                    if let Ok(outline) = outline {
                        window.paint_path(outline, Hsla::from(rgb(0x3e437d)));
                    }
                },
            )
            .size(px(AGENT_BLOB_SIZE)),
        )
        .child(eye(pose.left_eye, pose.left_eye_size))
        .child(eye(pose.right_eye, pose.right_eye_size))
        .child(
            div()
                .absolute()
                .left(px(pose.mouth.0 * scale))
                .top(px(pose.mouth.1 * scale))
                .w(px(pose.mouth.2 * scale))
                .h(px(pose.mouth.3 * scale))
                .rounded_full()
                .bg(rgb(0xf1ecdf)),
        )
        .into_any_element()
}

fn midpoint(left: (f32, f32), right: (f32, f32)) -> (f32, f32) {
    ((left.0 + right.0) / 2., (left.1 + right.1) / 2.)
}

fn tool_group_shows_activity(
    session_has_active_turn: bool,
    item_index: usize,
    item_count: usize,
    has_running_tool: bool,
) -> bool {
    has_running_tool || (session_has_active_turn && item_index == item_count.saturating_sub(1))
}

fn tool_group_is_open(explicit_expansion: Option<bool>) -> bool {
    explicit_expansion.unwrap_or(false)
}

fn render_tool_group_summary(
    summary: String,
    group_key: &str,
    show_activity: bool,
    tool_count: usize,
    failed_count: usize,
    active_elapsed: Option<Duration>,
    completed_elapsed: Option<Duration>,
) -> gpui::AnyElement {
    if show_activity {
        return render_working_tool_summary(
            format!("tool-group-{group_key}"),
            active_elapsed.unwrap_or_default(),
            tool_count,
        );
    }

    if let Some(elapsed) = completed_elapsed {
        return StyledText::new(worked_tool_summary(elapsed, tool_count, failed_count))
            .into_any_element();
    }

    StyledText::new(summary).into_any_element()
}

fn render_working_text(animation_key: String, elapsed: Duration) -> gpui::AnyElement {
    render_working_label(
        animation_key,
        format!("Working for {}", format_duration(elapsed)),
    )
}

fn render_working_tool_summary(
    animation_key: String,
    elapsed: Duration,
    tool_count: usize,
) -> gpui::AnyElement {
    render_working_label(animation_key, working_tool_summary(elapsed, tool_count))
}

fn render_working_label(animation_key: String, label: String) -> gpui::AnyElement {
    let animated_label = label.clone();
    StyledText::new(label)
        .with_animation(
            SharedString::from(format!("working-shimmer-{animation_key}")),
            Animation::new(TOOL_GROUP_SHIMMER_DURATION).repeat(),
            move |text, progress| {
                text.with_highlights(shimmer_highlights(&animated_label, progress))
            },
        )
        .into_any_element()
}

fn working_tool_summary(elapsed: Duration, tool_count: usize) -> String {
    let noun = if tool_count == 1 { "tool" } else { "tools" };
    format!(
        "Working for {} · {tool_count} {noun}",
        format_duration(elapsed)
    )
}

fn worked_tool_summary(elapsed: Duration, tool_count: usize, failed_count: usize) -> String {
    let noun = if tool_count == 1 { "tool" } else { "tools" };
    let mut summary = format!(
        "Worked for {} · {tool_count} {noun}",
        format_duration(elapsed)
    );
    if failed_count > 0 {
        summary.push_str(&format!(" · {failed_count} failed"));
    }
    summary
}

fn format_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    let hours = total_seconds / 3_600;
    let minutes = total_seconds % 3_600 / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}h{minutes}m{seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m{seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn shimmer_highlights(text: &str, progress: f32) -> Vec<(Range<usize>, HighlightStyle)> {
    let character_count = text.chars().count();
    text.char_indices()
        .enumerate()
        .filter_map(|(character_index, (byte_index, character))| {
            let intensity = shimmer_intensity(character_index, character_count, progress);
            (intensity > 0.).then(|| {
                (
                    byte_index..byte_index + character.len_utf8(),
                    HighlightStyle {
                        color: Some(interpolate_hsla(
                            rgb(0x85898f).into(),
                            rgb(0xe3e5e8).into(),
                            intensity,
                        )),
                        ..Default::default()
                    },
                )
            })
        })
        .collect()
}

fn shimmer_intensity(character_index: usize, character_count: usize, progress: f32) -> f32 {
    if character_count == 0 {
        return 0.;
    }

    let character_position = if character_count == 1 {
        0.5
    } else {
        character_index as f32 / (character_count - 1) as f32
    };
    let band_center = progress.clamp(0., 1.) * (1. + 2. * TOOL_GROUP_SHIMMER_BAND_WIDTH)
        - TOOL_GROUP_SHIMMER_BAND_WIDTH;
    let distance = (character_position - band_center).abs();
    let intensity = (1. - distance / TOOL_GROUP_SHIMMER_BAND_WIDTH).clamp(0., 1.);
    intensity * intensity
}

fn interpolate_hsla(from: Hsla, to: Hsla, amount: f32) -> Hsla {
    let amount = amount.clamp(0., 1.);
    Hsla {
        h: from.h + (to.h - from.h) * amount,
        s: from.s + (to.s - from.s) * amount,
        l: from.l + (to.l - from.l) * amount,
        a: from.a + (to.a - from.a) * amount,
    }
}

fn transcript_reveal_animation() -> Animation {
    Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint())
}

fn stream_delta_animation() -> Animation {
    Animation::new(Duration::from_millis(120)).with_easing(ease_out_quint())
}

fn render_assistant_markdown(
    session_id: SessionId,
    index: usize,
    message: &ConversationMessage,
    is_live_tail: bool,
    previous_text: Option<&str>,
    window: &mut Window,
    cx: &mut App,
) -> gpui::AnyElement {
    let current_source = if is_live_tail {
        streaming_markdown_source(&message.text)
    } else {
        Cow::Borrowed(message.text.as_str())
    };
    let current = TextView::markdown(
        assistant_markdown_id(session_id, index, message.text.len(), is_live_tail),
        current_source.into_owned(),
        window,
        cx,
    )
    .style(conversation_markdown_style(cx))
    .selectable(true)
    .w_full();

    if !is_live_tail {
        return current.into_any_element();
    }

    let Some(previous_text) = previous_text.filter(|text| !text.is_empty()) else {
        return current
            .relative()
            .with_animation(
                SharedString::from(format!("assistant-reveal-{session_id}-{index}")),
                transcript_reveal_animation(),
                |text, delta| text.top(px(3.) - delta * px(3.)).opacity(delta),
            )
            .into_any_element();
    };

    let update_key = format!("{session_id}-{index}-{}", message.text.len());
    let previous = TextView::markdown(
        SharedString::from(format!(
            "assistant-markdown-{session_id}-{index}-previous-{}",
            previous_text.len()
        )),
        streaming_markdown_source(previous_text).into_owned(),
        window,
        cx,
    )
    .style(conversation_markdown_style(cx))
    .w_full()
    .absolute()
    .top_0()
    .left_0();
    let current = current.relative().with_animation(
        SharedString::from(format!("assistant-stream-new-{update_key}")),
        stream_delta_animation(),
        |text, delta| text.opacity(delta),
    );

    div()
        .relative()
        .w_full()
        .child(previous)
        .child(current)
        .into_any_element()
}

fn streaming_markdown_source(markdown: &str) -> Cow<'_, str> {
    let Some((syntax_start, label_start, label_end)) = incomplete_inline_link(markdown) else {
        return Cow::Borrowed(markdown);
    };

    let mut stabilized = String::with_capacity(syntax_start + label_end - label_start);
    stabilized.push_str(&markdown[..syntax_start]);
    stabilized.push_str(&markdown[label_start..label_end]);
    Cow::Owned(stabilized)
}

fn incomplete_inline_link(markdown: &str) -> Option<(usize, usize, usize)> {
    let mut label_starts = Vec::new();
    let mut escaped = false;
    for (index, character) in markdown.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == '[' {
            label_starts.push(index);
            continue;
        }
        if character != ']' {
            continue;
        }

        let label_start = label_starts.pop()?;
        let destination_start = index + character.len_utf8();
        if !markdown[destination_start..].starts_with('(') {
            if destination_start == markdown.len() {
                return Some((
                    link_syntax_start(markdown, label_start),
                    label_start + 1,
                    index,
                ));
            }
            continue;
        }
        let destination_start = destination_start + 1;
        if markdown_destination_is_closed(&markdown[destination_start..]) {
            continue;
        }

        return Some((
            link_syntax_start(markdown, label_start),
            label_start + 1,
            index,
        ));
    }
    label_starts.first().copied().map(|label_start| {
        (
            link_syntax_start(markdown, label_start),
            label_start + 1,
            markdown.len(),
        )
    })
}

fn link_syntax_start(markdown: &str, label_start: usize) -> usize {
    label_start
        .checked_sub(1)
        .filter(|start| markdown.as_bytes()[*start] == b'!')
        .unwrap_or(label_start)
}

fn markdown_destination_is_closed(destination: &str) -> bool {
    let mut depth = 1_u32;
    let mut escaped = false;
    for character in destination.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        match character {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn assistant_markdown_id(
    session_id: SessionId,
    index: usize,
    text_bytes: usize,
    is_live_tail: bool,
) -> SharedString {
    if is_live_tail {
        format!("assistant-markdown-{session_id}-{index}-live-{text_bytes}").into()
    } else {
        format!("assistant-markdown-{session_id}-{index}").into()
    }
}

fn trailing_assistant_text(conversation: &[ConversationItem]) -> Option<&str> {
    let ConversationItem::Message(message) = conversation.last()? else {
        return None;
    };
    (message.role == ConversationRole::Assistant && !message.text.is_empty())
        .then_some(message.text.as_str())
}

fn pinned_bottom_offsets(
    previous_max_offset: Pixels,
    new_max_offset: Pixels,
    current_content_offset: Pixels,
) -> (Pixels, Pixels) {
    (
        -new_max_offset,
        current_content_offset + new_max_offset - previous_max_offset,
    )
}

fn next_content_shift_offset(current: Pixels, elapsed: Duration) -> Pixels {
    if current.abs() <= px(CONTENT_SHIFT_SETTLE_DISTANCE) {
        return px(0.);
    }

    let elapsed_seconds = elapsed.max(Duration::from_millis(1)).as_secs_f32();
    let time_constant_seconds = CONTENT_SHIFT_TIME_CONSTANT.as_secs_f32();
    let progress = 1. - (-elapsed_seconds / time_constant_seconds).exp();
    current * (1. - progress)
}

fn is_near_animated_bottom(offset_y: Pixels, max_offset: Pixels, content_offset_y: Pixels) -> bool {
    is_near_bottom(offset_y, unshifted_max_offset(max_offset, content_offset_y))
}

fn unshifted_max_offset(max_offset: Pixels, content_offset_y: Pixels) -> Pixels {
    max_offset - content_offset_y
}

fn is_near_bottom(offset_y: Pixels, max_offset: Pixels) -> bool {
    max_offset + offset_y <= px(BOTTOM_FOLLOW_THRESHOLD)
}

fn desktop_key_bindings() -> [KeyBinding; 3] {
    [
        KeyBinding::new("cmd-shift-a", ArchiveActiveSession, None),
        KeyBinding::new("cmd-n", NewSession, None),
        KeyBinding::new("cmd-q", Quit, None),
    ]
}

fn main() {
    Application::new()
        .with_assets(DesktopAssets)
        .run(|cx: &mut App| {
            gpui_component::init(cx);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys(desktop_key_bindings());
            let theme = gpui_component::Theme::global_mut(cx);
            theme.background = gpui::transparent_black();
            theme.font_family = "Inter Variable".into();
            let bounds = Bounds::centered(None, size(px(1040.), px(700.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    window_background: WindowBackgroundAppearance::Blurred,
                    ..Default::default()
                },
                |window, cx| {
                    let shell = cx.new(|cx| DesktopShell::new(window, cx));
                    let archive_session_shell = shell.downgrade();
                    cx.on_action(move |_: &ArchiveActiveSession, cx| {
                        let _ = archive_session_shell.update(cx, |shell, cx| {
                            shell.archive_active_session(cx);
                        });
                    });
                    let new_session_shell = shell.downgrade();
                    cx.on_action(move |_: &NewSession, cx| {
                        let Some(window_handle) = cx.active_window() else {
                            return;
                        };
                        let _ = window_handle.update(cx, |_, window, cx| {
                            let _ = new_session_shell.update(cx, |shell, cx| {
                                shell.start_new_session(window, cx);
                            });
                        });
                    });
                    cx.new(|cx| gpui_component::Root::new(shell, window, cx))
                },
            )
            .expect("failed to open the Aetherflow window");
            cx.activate(true);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherflow_pi::PiMessage;
    use aetherflow_storage::{AgentId, SessionAssociation, SessionWorkspace};
    use serde_json::json;

    fn session_event(message: serde_json::Value) -> SessionEvent {
        SessionEvent {
            sequence: 1,
            session_id: SessionId::new(),
            agent_id: AgentId::new(),
            association: SessionAssociation::Standalone,
            payload: SessionEventPayload::Pi {
                message: Box::new(
                    serde_json::from_value::<PiMessage>(message).expect("valid Pi event"),
                ),
            },
        }
    }

    #[test]
    fn truncation_is_unicode_safe() {
        assert_eq!(truncate("hello", 5), "hello");
        assert_eq!(truncate("héllo world", 5), "héllo…");
    }

    #[test]
    fn stale_completion_does_not_overwrite_a_newer_request_state() {
        let mut state = SessionRequestState::Idle;

        assert!(!state.transition(SessionRequestState::Steering, SessionRequestState::Idle));
        assert_eq!(state, SessionRequestState::Idle);
    }

    #[test]
    fn matching_request_transition_updates_the_state() {
        let mut state = SessionRequestState::Steering;

        assert!(state.transition(SessionRequestState::Steering, SessionRequestState::Idle));
        assert_eq!(state, SessionRequestState::Idle);
    }

    #[test]
    fn only_the_correlated_response_matches_a_local_request() {
        assert!(session_response_matches_request(
            SessionRequestState::Steering,
            Some("steer-2"),
            SessionRequestState::Steering,
            Some("steer-2"),
        ));
        assert!(!session_response_matches_request(
            SessionRequestState::Steering,
            Some("steer-2"),
            SessionRequestState::Steering,
            Some("steer-1"),
        ));
        assert!(!session_response_matches_request(
            SessionRequestState::Steering,
            Some("steer-2"),
            SessionRequestState::Steering,
            None,
        ));
    }

    #[test]
    fn follower_reconnect_delay_is_bounded_exponential_backoff() {
        assert_eq!(
            session_follow_reconnect_delay(1),
            Duration::from_millis(100)
        );
        assert_eq!(
            session_follow_reconnect_delay(2),
            Duration::from_millis(200)
        );
        assert_eq!(
            session_follow_reconnect_delay(5),
            Duration::from_millis(1_600)
        );
        assert_eq!(
            session_follow_reconnect_delay(20),
            Duration::from_millis(1_600)
        );
    }

    #[test]
    fn runtime_state_is_derived_from_pi_events() {
        let events = [
            session_event(json!({ "type": "agent_start" })),
            session_event(json!({
                "type": "queue_update",
                "steering": ["focus the tests"],
                "followUp": ["then update docs"]
            })),
            session_event(json!({
                "type": "agent_end",
                "messages": [],
                "willRetry": false
            })),
        ];

        assert_eq!(
            runtime_state_from_events(&events),
            SessionRuntimeState {
                turn_phase: SessionTurnPhase::Active,
                steering_queue: vec!["focus the tests".to_owned()],
                follow_up_queue: vec!["then update docs".to_owned()],
            }
        );
    }

    #[test]
    fn sidebar_indicator_prioritizes_work_over_attention() {
        let active = SessionRuntimeState {
            turn_phase: SessionTurnPhase::Active,
            ..SessionRuntimeState::default()
        };

        assert_eq!(
            session_sidebar_indicator(false, &active, SessionRequestState::Idle, true),
            SessionSidebarIndicator::Working
        );
        assert_eq!(
            session_sidebar_indicator(
                false,
                &SessionRuntimeState::default(),
                SessionRequestState::Submitting,
                false,
            ),
            SessionSidebarIndicator::Working
        );
    }

    #[test]
    fn sidebar_attention_is_visible_only_for_an_unselected_idle_session() {
        let idle = SessionRuntimeState {
            turn_phase: SessionTurnPhase::Settled,
            ..SessionRuntimeState::default()
        };

        assert_eq!(
            session_sidebar_indicator(false, &idle, SessionRequestState::Idle, true),
            SessionSidebarIndicator::Attention
        );
        assert_eq!(
            session_sidebar_indicator(true, &idle, SessionRequestState::Idle, true),
            SessionSidebarIndicator::None
        );
    }

    #[test]
    fn only_background_terminal_events_request_sidebar_attention() {
        let mut settled = session_event(json!({ "type": "agent_settled" }));
        let session_id = settled.session_id;
        let agent_end = session_event(json!({
            "type": "agent_end",
            "messages": [],
            "willRetry": false
        }));
        let stopped = SessionEvent {
            sequence: 2,
            session_id,
            agent_id: settled.agent_id,
            association: settled.association,
            payload: SessionEventPayload::Stopped { error: None },
        };

        assert!(session_event_requests_sidebar_attention(None, &settled));
        assert!(!session_event_requests_sidebar_attention(
            Some(session_id),
            &settled
        ));
        assert!(!session_event_requests_sidebar_attention(None, &agent_end));
        assert!(session_event_requests_sidebar_attention(None, &stopped));

        settled.sequence = 3;
        assert!(session_event_requests_sidebar_attention(None, &settled));
    }

    #[test]
    fn agent_end_does_not_settle_the_turn() {
        let mut state = SessionRuntimeState::default();

        apply_runtime_event(&mut state, &session_event(json!({ "type": "agent_start" })));
        apply_runtime_event(
            &mut state,
            &session_event(json!({
                "type": "agent_end",
                "messages": [],
                "willRetry": false
            })),
        );
        assert!(state.has_active_turn());

        apply_runtime_event(
            &mut state,
            &session_event(json!({ "type": "agent_settled" })),
        );
        assert_eq!(state.turn_phase, SessionTurnPhase::Settled);
    }

    #[test]
    fn replay_reconciles_submitting_only_after_observing_a_turn_lifecycle() {
        assert_eq!(
            reconcile_replayed_request_state(
                SessionRequestState::Submitting,
                SessionTurnPhase::Unknown,
            ),
            SessionRequestState::Submitting,
        );
        assert_eq!(
            reconcile_replayed_request_state(
                SessionRequestState::Submitting,
                SessionTurnPhase::Active,
            ),
            SessionRequestState::Idle,
        );
        assert_eq!(
            reconcile_replayed_request_state(
                SessionRequestState::Submitting,
                SessionTurnPhase::Settled,
            ),
            SessionRequestState::Idle,
        );
    }

    #[test]
    fn replay_ignores_lifecycle_events_at_the_submission_baseline() {
        let mut historical_settled = session_event(json!({ "type": "agent_settled" }));
        historical_settled.sequence = 5;
        let mut current_start = session_event(json!({ "type": "agent_start" }));
        current_start.sequence = 6;

        assert_eq!(
            runtime_state_from_events_after(&[historical_settled.clone()], 5).turn_phase,
            SessionTurnPhase::Unknown,
        );
        assert_eq!(
            runtime_state_from_events_after(&[historical_settled, current_start], 5).turn_phase,
            SessionTurnPhase::Active,
        );
    }

    #[test]
    fn inconclusive_replay_preserves_an_optimistic_submission() {
        let optimistic = ConversationMessage {
            role: ConversationRole::User,
            text: "new prompt".to_owned(),
            images: Vec::new(),
        };
        let mut agent_start = session_event(json!({ "type": "agent_start" }));
        agent_start.sequence = 6;
        let replay_confirms_submission =
            replay_contains_completed_user_after(&[agent_start], 5, &optimistic);

        assert!(!replay_confirms_submission);
        assert!(!should_replace_conversation_from_replay(
            true,
            false,
            true,
            replay_confirms_submission,
        ));
        assert!(should_replace_conversation_from_replay(
            true, false, true, true,
        ));
    }

    #[test]
    fn dormant_followers_are_retained_only_for_visible_or_active_sessions() {
        let idle = SessionRuntimeState {
            turn_phase: SessionTurnPhase::Settled,
            ..Default::default()
        };
        let active = SessionRuntimeState {
            turn_phase: SessionTurnPhase::Active,
            ..Default::default()
        };

        assert!(!should_retain_session_follower(
            false,
            &idle,
            SessionRequestState::Idle,
        ));
        assert!(should_retain_session_follower(
            true,
            &idle,
            SessionRequestState::Idle,
        ));
        assert!(should_retain_session_follower(
            false,
            &active,
            SessionRequestState::Idle,
        ));
        assert!(should_retain_session_follower(
            false,
            &idle,
            SessionRequestState::Submitting,
        ));
    }

    #[test]
    fn cancelling_a_follower_removes_its_owner_and_signals_the_task() {
        let session_id = SessionId::new();
        let (cancel, mut cancelled) = oneshot::channel();
        let mut followers = HashMap::from([(
            session_id,
            SessionFollowerHandle {
                generation: 7,
                cancel,
                cursor: Arc::new(AtomicU64::new(0)),
            },
        )]);

        cancel_session_follower(&mut followers, session_id);

        assert!(!followers.contains_key(&session_id));
        assert_eq!(cancelled.try_recv(), Ok(()));
    }

    #[test]
    fn stale_follower_generation_cannot_match_its_replacement() {
        let session_id = SessionId::new();
        let (cancel, _) = oneshot::channel();
        let followers = HashMap::from([(
            session_id,
            SessionFollowerHandle {
                generation: 8,
                cancel,
                cursor: Arc::new(AtomicU64::new(0)),
            },
        )]);

        assert!(!session_follower_is_current(&followers, session_id, 7));
        assert!(session_follower_is_current(&followers, session_id, 8));
    }

    #[test]
    fn durable_steering_message_replaces_pending_presentation_after_tools() {
        let session_id = SessionId::new();
        let steering = ConversationMessage {
            role: ConversationRole::User,
            text: "steering".to_owned(),
            images: Vec::new(),
        };
        let mut pending = HashMap::from([(
            session_id,
            VecDeque::from([PendingUserMessage {
                after_sequence: 10,
                message: steering.clone(),
            }]),
        )]);
        let mut transcript = Vec::new();
        apply_conversation_event(
            &mut transcript,
            &session_event(json!({
                "type": "tool_execution_start",
                "toolCallId": "call-1",
                "toolName": "read",
                "args": { "path": "src/main.rs" }
            })),
        );
        let mut completed = session_event(json!({
            "type": "message_end",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": "steering" }]
            }
        }));
        completed.sequence = 11;
        let completed_message = match &completed.payload {
            SessionEventPayload::Pi { message } => {
                completed_user_message(message.event()).expect("completed user message")
            }
            SessionEventPayload::Stopped { .. } => unreachable!(),
        };

        reconcile_pending_steering_message(
            &mut pending,
            session_id,
            completed.sequence,
            &completed_message,
        );
        apply_conversation_event(&mut transcript, &completed);

        assert!(!pending.contains_key(&session_id));
        assert_eq!(
            transcript
                .iter()
                .filter(|item| **item == ConversationItem::Message(steering.clone()))
                .count(),
            1,
        );
    }

    #[test]
    fn replay_reconciles_pending_steering_with_durable_messages() {
        let session_id = SessionId::new();
        let steering = ConversationMessage {
            role: ConversationRole::User,
            text: "steering".to_owned(),
            images: Vec::new(),
        };
        let mut pending = HashMap::from([(
            session_id,
            VecDeque::from([PendingUserMessage {
                after_sequence: 0,
                message: steering,
            }]),
        )]);
        let events = [session_event(json!({
            "type": "message_end",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": "steering" }]
            }
        }))];

        reconcile_pending_steering_from_replay(
            &mut pending,
            session_id,
            &events,
            SessionTurnPhase::Active,
        );

        assert!(!pending.contains_key(&session_id));
    }

    #[test]
    fn replay_does_not_match_steering_before_its_dispatch_baseline() {
        let session_id = SessionId::new();
        let steering = ConversationMessage {
            role: ConversationRole::User,
            text: "same words".to_owned(),
            images: Vec::new(),
        };
        let mut pending = HashMap::from([(
            session_id,
            VecDeque::from([PendingUserMessage {
                after_sequence: 5,
                message: steering,
            }]),
        )]);
        let older = session_event(json!({
            "type": "message_end",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": "same words" }]
            }
        }));

        reconcile_pending_steering_from_replay(
            &mut pending,
            session_id,
            &[older],
            SessionTurnPhase::Active,
        );

        assert!(pending.contains_key(&session_id));
    }

    #[test]
    fn pending_prompt_survives_until_a_newer_matching_durable_message() {
        let session_id = SessionId::new();
        let message = ConversationMessage {
            role: ConversationRole::User,
            text: "prompt".to_owned(),
            images: Vec::new(),
        };
        let mut pending = HashMap::from([(
            session_id,
            PendingUserMessage {
                after_sequence: 5,
                message: message.clone(),
            },
        )]);

        reconcile_pending_prompt_message(&mut pending, session_id, 5, &message);
        assert!(pending.contains_key(&session_id));

        reconcile_pending_prompt_message(&mut pending, session_id, 6, &message);
        assert!(!pending.contains_key(&session_id));
    }

    #[test]
    fn shimmer_band_moves_across_the_tool_group_heading() {
        assert_eq!(shimmer_intensity(2, 5, 0.5), 1.);
        assert_eq!(shimmer_intensity(0, 5, 0.5), 0.);
        assert_eq!(shimmer_intensity(4, 5, 0.5), 0.);
    }

    #[test]
    fn shimmer_highlights_use_unicode_byte_boundaries() {
        let highlights = shimmer_highlights("a·b", 0.5);

        assert!(highlights.iter().any(|(range, _)| range == &(1..3)));
        assert!(
            highlights
                .iter()
                .all(|(range, _)| "a·b".is_char_boundary(range.start)
                    && "a·b".is_char_boundary(range.end))
        );
    }

    #[test]
    fn dropped_images_are_validated_from_their_bytes() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let image_path = directory.path().join("screenshot.png");
        image::DynamicImage::new_rgba8(2, 2)
            .save_with_format(&image_path, image::ImageFormat::Png)
            .expect("write test image");

        let image = load_conversation_image(&image_path).expect("valid dropped image");

        assert_eq!(image.mime_type, "image/png");
        assert!(!image.data().is_empty());
    }

    #[test]
    fn agent_blob_states_share_topology_and_interpolate() {
        let idle = agent_blob_pose(AgentBlobState::Idle, 0.);
        let working = agent_blob_pose(AgentBlobState::Working, 0.);
        let midpoint = interpolate_agent_blob_pose(idle, working, 0.5);

        assert_eq!(idle.outline.len(), working.outline.len());
        assert_eq!(
            midpoint.outline[0],
            (
                (idle.outline[0].0 + working.outline[0].0) / 2.,
                (idle.outline[0].1 + working.outline[0].1) / 2.,
            )
        );
        assert_eq!(
            midpoint.left_eye,
            (
                (idle.left_eye.0 + working.left_eye.0) / 2.,
                (idle.left_eye.1 + working.left_eye.1) / 2.,
            )
        );
    }

    #[test]
    fn idle_agent_blob_breathes_and_blinks_between_long_open_eye_intervals() {
        let resting = agent_blob_pose(AgentBlobState::Idle, 0.);
        let breathing = agent_blob_pose(AgentBlobState::Idle, 1.25);
        let blinking = agent_blob_pose(AgentBlobState::Idle, 5.46);

        assert_ne!(resting.outline, breathing.outline);
        assert_eq!(idle_blink_openness(0.), 1.);
        assert_eq!(idle_blink_openness(5.), 1.);
        assert!(idle_blink_openness(5.46) < 0.2);
        assert!(blinking.left_eye_size.1 < resting.left_eye_size.1);
    }

    #[test]
    fn agent_blob_expressions_change_within_a_state() {
        let idle_centered = agent_blob_pose(AgentBlobState::Idle, 1.);
        let idle_looking_left = agent_blob_pose(AgentBlobState::Idle, 3.);
        let thinking_a = agent_blob_pose(AgentBlobState::Thinking, 0.);
        let thinking_b = agent_blob_pose(AgentBlobState::Thinking, 3.);
        let working_a = agent_blob_pose(AgentBlobState::Working, 0.);
        let working_b = agent_blob_pose(AgentBlobState::Working, 0.5);

        assert_ne!(idle_centered.left_eye, idle_looking_left.left_eye);
        assert_ne!(thinking_a.left_eye_size, thinking_b.left_eye_size);
        assert_ne!(thinking_a.right_eye_size, thinking_b.right_eye_size);
        assert_ne!(working_a.left_eye, working_b.left_eye);
    }

    #[test]
    fn agent_blob_transition_progress_is_smooth_and_bounded() {
        assert_eq!(
            agent_blob_transition_progress(Duration::ZERO, AGENT_BLOB_TRANSITION_DURATION),
            0.
        );
        assert_eq!(
            agent_blob_transition_progress(
                AGENT_BLOB_TRANSITION_DURATION,
                AGENT_BLOB_TRANSITION_DURATION,
            ),
            1.
        );
        assert_eq!(
            agent_blob_transition_progress(
                AGENT_BLOB_TRANSITION_DURATION * 2,
                AGENT_BLOB_TRANSITION_DURATION,
            ),
            1.
        );
    }

    #[test]
    fn active_turn_keeps_activity_on_its_last_tool_group_between_calls() {
        assert!(tool_group_shows_activity(true, 2, 3, false));
        assert!(!tool_group_shows_activity(true, 1, 3, false));
        assert!(!tool_group_shows_activity(false, 2, 3, false));
        assert!(tool_group_shows_activity(false, 1, 3, true));
    }

    #[test]
    fn tool_groups_expand_only_from_explicit_user_state() {
        assert!(!tool_group_is_open(None));
        assert!(tool_group_is_open(Some(true)));
        assert!(!tool_group_is_open(Some(false)));
    }

    #[test]
    fn working_tool_summary_reports_the_live_tool_count() {
        assert_eq!(
            working_tool_summary(Duration::from_secs(8), 1),
            "Working for 8s · 1 tool"
        );
        assert_eq!(
            working_tool_summary(Duration::from_secs(113), 3),
            "Working for 1m53s · 3 tools"
        );
    }

    #[test]
    fn worked_tool_summary_preserves_duration_and_failures() {
        assert_eq!(
            worked_tool_summary(Duration::from_secs(113), 3, 0),
            "Worked for 1m53s · 3 tools"
        );
        assert_eq!(
            worked_tool_summary(Duration::from_secs(3_723), 2, 1),
            "Worked for 1h2m3s · 2 tools · 1 failed"
        );
    }

    #[test]
    fn short_uuid_uses_the_first_eight_characters() {
        assert_eq!(
            short_uuid("12345678-1234-1234-1234-123456789abc"),
            "12345678"
        );
    }

    #[gpui::test]
    fn cmd_shift_a_dispatches_archive_active_session(cx: &mut gpui::TestAppContext) {
        let dispatch_count = std::rc::Rc::new(std::cell::Cell::new(0));
        let observed_dispatch_count = dispatch_count.clone();
        cx.update(|cx| {
            cx.bind_keys(desktop_key_bindings());
            cx.on_action(move |_: &ArchiveActiveSession, _| {
                observed_dispatch_count.set(observed_dispatch_count.get() + 1);
            });
        });

        let cx = cx.add_empty_window();
        cx.simulate_keystrokes("cmd-shift-a");

        assert_eq!(dispatch_count.get(), 1);
    }

    #[test]
    fn composer_suggestion_window_keeps_keyboard_selection_visible() {
        assert_eq!(composer_suggestion_window(20, 0), 0..7);
        assert_eq!(composer_suggestion_window(20, 10), 7..14);
        assert_eq!(composer_suggestion_window(20, 19), 13..20);
        assert_eq!(composer_suggestion_window(3, 2), 0..3);
    }

    #[test]
    fn workspace_plus_targets_the_workspace_that_was_clicked() {
        let requested_target = (WorkspaceId::new(), DirectoryId::new());
        let selected_session_target = (WorkspaceId::new(), DirectoryId::new());

        assert_eq!(
            new_session_target(Some(requested_target), Some(selected_session_target)),
            Some(requested_target)
        );
        assert_eq!(
            new_session_target(None, Some(selected_session_target)),
            Some(selected_session_target)
        );
    }

    #[test]
    fn refresh_preserves_a_valid_selection_and_falls_back_to_the_first_session() {
        let first = SessionDescriptor {
            id: SessionId::new(),
            agent_id: AgentId::new(),
            association: SessionAssociation::Standalone,
            workspace: SessionWorkspace {
                workspace_id: WorkspaceId::new(),
                working_directory_id: DirectoryId::new(),
            },
            title: Some("First".to_owned()),
            archived: false,
            updated_at_ms: 2,
        };
        let second = SessionDescriptor {
            id: SessionId::new(),
            agent_id: AgentId::new(),
            association: SessionAssociation::Standalone,
            workspace: SessionWorkspace {
                workspace_id: WorkspaceId::new(),
                working_directory_id: DirectoryId::new(),
            },
            title: Some("Second".to_owned()),
            archived: false,
            updated_at_ms: 1,
        };
        let first_id = first.id;
        let second_id = second.id;
        let sessions = [first, second];

        assert_eq!(
            selection_after_refresh(Some(second_id), &sessions),
            Some(second_id)
        );
        assert_eq!(
            selection_after_refresh(Some(SessionId::new()), &sessions),
            Some(first_id)
        );
        assert_eq!(selection_after_refresh(Some(first_id), &[]), None);
    }

    #[test]
    fn only_selected_unarchived_sessions_are_archive_targets() {
        let session = SessionDescriptor {
            id: SessionId::new(),
            agent_id: AgentId::new(),
            association: SessionAssociation::Standalone,
            workspace: SessionWorkspace {
                workspace_id: WorkspaceId::new(),
                working_directory_id: DirectoryId::new(),
            },
            title: Some("Selected".to_owned()),
            archived: false,
            updated_at_ms: 1,
        };
        let session_id = session.id;

        assert_eq!(
            archive_target_session_id(Some(session_id), std::slice::from_ref(&session)),
            Some(session_id)
        );
        assert_eq!(
            archive_target_session_id(None, std::slice::from_ref(&session)),
            None
        );
        assert_eq!(
            archive_target_session_id(Some(SessionId::new()), std::slice::from_ref(&session)),
            None
        );

        let archived_session = SessionDescriptor {
            archived: true,
            ..session
        };
        assert_eq!(
            archive_target_session_id(Some(session_id), &[archived_session]),
            None
        );
    }

    #[test]
    fn relative_activity_time_stays_compact() {
        let now = 10_000_000;
        assert_eq!(relative_time(now, now), "now");
        assert_eq!(relative_time(now - 120_000, now), "2m");
        assert_eq!(relative_time(now - 7_200_000, now), "2h");
    }

    #[test]
    fn assistant_deltas_append_to_the_current_response() {
        let mut messages = vec![ConversationItem::Message(ConversationMessage {
            role: ConversationRole::Assistant,
            text: "Hello".to_owned(),
            images: Vec::new(),
        })];

        transcript::append_assistant_delta(&mut messages, ", world");

        let ConversationItem::Message(message) = &messages[0] else {
            panic!("message expected")
        };
        assert_eq!(message.text, "Hello, world");
    }

    #[test]
    fn assistant_delta_creates_a_response_when_needed() {
        let mut messages = Vec::new();

        transcript::append_assistant_delta(&mut messages, "Hello");

        assert_eq!(
            messages,
            vec![ConversationItem::Message(ConversationMessage {
                role: ConversationRole::Assistant,
                text: "Hello".to_owned(),
                images: Vec::new(),
            })]
        );
    }

    #[test]
    fn assistant_delta_does_not_merge_across_a_user_message() {
        let mut messages = vec![
            ConversationItem::Message(ConversationMessage {
                role: ConversationRole::Assistant,
                text: "First response.".to_owned(),
                images: Vec::new(),
            }),
            ConversationItem::Message(ConversationMessage {
                role: ConversationRole::User,
                text: "Continue.".to_owned(),
                images: Vec::new(),
            }),
        ];

        transcript::append_assistant_delta(&mut messages, "Second response.");

        assert_eq!(messages.len(), 3);
        let ConversationItem::Message(first) = &messages[0] else {
            panic!("message expected")
        };
        let ConversationItem::Message(last) = &messages[2] else {
            panic!("message expected")
        };
        assert_eq!(first.text, "First response.");
        assert_eq!(last.role, ConversationRole::Assistant);
        assert_eq!(last.text, "Second response.");
    }

    #[test]
    fn only_the_active_turn_shows_a_working_placeholder_after_cancellation() {
        let messages = [
            ConversationItem::Message(ConversationMessage {
                role: ConversationRole::User,
                text: "First turn".to_owned(),
                images: Vec::new(),
            }),
            ConversationItem::Message(ConversationMessage {
                role: ConversationRole::Assistant,
                text: String::new(),
                images: Vec::new(),
            }),
            ConversationItem::Message(ConversationMessage {
                role: ConversationRole::User,
                text: "Try again".to_owned(),
                images: Vec::new(),
            }),
            ConversationItem::Message(ConversationMessage {
                role: ConversationRole::Assistant,
                text: String::new(),
                images: Vec::new(),
            }),
        ];

        let visible_working_placeholders = messages
            .iter()
            .enumerate()
            .filter(|(index, item)| {
                should_render_conversation_item(item, *index, messages.len(), true)
                    && matches!(
                        item,
                        ConversationItem::Message(ConversationMessage {
                            role: ConversationRole::Assistant,
                            text,
                            ..
                        }) if text.is_empty()
                    )
            })
            .count();

        assert_eq!(visible_working_placeholders, 1);
    }

    #[test]
    fn bottom_following_stops_after_scrolling_away() {
        assert!(is_near_bottom(px(-200.), px(200.)));
        assert!(is_near_bottom(px(-175.), px(200.)));
        assert!(!is_near_bottom(px(-150.), px(200.)));
        assert!(is_near_bottom(px(0.), px(0.)));
    }

    #[test]
    fn content_shift_moves_toward_zero_without_snapping() {
        let next = next_content_shift_offset(px(100.), Duration::from_millis(16));

        assert!(next < px(100.));
        assert!(next > px(0.));
        assert_eq!(
            next_content_shift_offset(px(0.25), Duration::from_millis(16)),
            px(0.)
        );
    }

    #[test]
    fn bottom_follow_keeps_the_scroll_position_pinned() {
        let (scroll_y, content_offset_y) = pinned_bottom_offsets(px(100.), px(140.), px(0.));

        assert_eq!(scroll_y, px(-140.));
        assert_eq!(content_offset_y, px(40.));
        assert_eq!(scroll_y + content_offset_y, px(-100.));
    }

    #[test]
    fn bottom_follow_does_not_treat_its_visual_offset_as_user_scrolling() {
        assert!(is_near_animated_bottom(px(-140.), px(180.), px(40.)));
        assert!(!is_near_animated_bottom(px(-100.), px(180.), px(40.)));
    }

    #[test]
    fn repeated_growth_does_not_count_the_existing_visual_offset_twice() {
        let previous_max_offset = unshifted_max_offset(px(180.), px(40.));
        let new_max_offset = unshifted_max_offset(px(200.), px(40.));
        let (scroll_y, content_offset_y) =
            pinned_bottom_offsets(previous_max_offset, new_max_offset, px(40.));

        assert_eq!(scroll_y, px(-160.));
        assert_eq!(content_offset_y, px(60.));
    }

    #[test]
    fn completed_pi_messages_rebuild_a_conversation() {
        let events = [
            session_event(json!({
                "type": "message_end",
                "message": {
                    "role": "user",
                    "content": [{ "type": "text", "text": "Where are we?" }]
                }
            })),
            session_event(json!({
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "contentIndex": 0,
                    "delta": "In the archive."
                }
            })),
            session_event(json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "Recall context" },
                        { "type": "text", "text": "In the " },
                        { "type": "text", "text": "archive." }
                    ]
                }
            })),
        ];

        assert_eq!(
            conversation_from_events(&events),
            vec![
                ConversationItem::Message(ConversationMessage {
                    role: ConversationRole::User,
                    text: "Where are we?".to_owned(),
                    images: Vec::new(),
                }),
                ConversationItem::Message(ConversationMessage {
                    role: ConversationRole::Assistant,
                    text: "In the archive.".to_owned(),
                    images: Vec::new(),
                }),
            ]
        );
    }

    #[test]
    fn live_markdown_updates_bypass_the_debounced_view_state() {
        let session_id = SessionId::new();

        assert_ne!(
            assistant_markdown_id(session_id, 2, 1, true),
            assistant_markdown_id(session_id, 2, 80, true),
        );
        assert_eq!(
            assistant_markdown_id(session_id, 2, 1, false),
            assistant_markdown_id(session_id, 2, 80, false),
        );
    }

    #[test]
    fn incomplete_streamed_links_do_not_render_markdown_syntax_or_destinations() {
        let complete_link = "See [the docs](file:///tmp/complete.md)";
        for prefix_end in complete_link
            .char_indices()
            .map(|(index, character)| index + character.len_utf8())
            .filter(|prefix_end| *prefix_end < complete_link.len())
        {
            let rendered = streaming_markdown_source(&complete_link[..prefix_end]);
            assert!(!rendered.contains('['), "rendered {rendered:?}");
            assert!(!rendered.contains(']'), "rendered {rendered:?}");
            assert!(!rendered.contains("file:///"), "rendered {rendered:?}");
        }
        assert_eq!(
            streaming_markdown_source("See [the docs](file:///tmp/incomplete"),
            "See the docs"
        );
        assert_eq!(
            streaming_markdown_source("See [the docs](file:///tmp/a_(draft).md"),
            "See the docs"
        );
        assert_eq!(
            streaming_markdown_source("See [the docs](file:///tmp/complete.md)"),
            "See [the docs](file:///tmp/complete.md)"
        );
    }

    #[test]
    fn conversation_history_uses_transport_safe_event_pages() {
        assert_eq!(
            CONVERSATION_EVENT_PAGE_SIZE,
            DEFAULT_SESSION_EVENT_PAGE_SIZE
        );
    }

    #[test]
    fn workspace_folder_geometry_interpolates_between_closed_and_open_shapes() {
        assert_eq!(
            workspace_folder_geometry(0.),
            WorkspaceFolderGeometry {
                back_left_end: (3., 17.5),
                back_right_end: (21., 17.5),
                top_left: (3., 8.5),
                top_right: (21., 8.5),
                bottom_right: (21., 17.5),
                bottom_left: (3., 17.5),
            }
        );
        assert_eq!(
            workspace_folder_geometry(0.5),
            WorkspaceFolderGeometry {
                back_left_end: (3., 12.25),
                back_right_end: (21., 13.75),
                top_left: (3.75, 9.25),
                top_right: (21.25, 9.25),
                bottom_right: (19.75, 18.25),
                bottom_left: (3.25, 18.25),
            }
        );
        assert_eq!(
            workspace_folder_geometry(1.),
            WorkspaceFolderGeometry {
                back_left_end: (3., 7.),
                back_right_end: (21., 10.),
                top_left: (4.5, 10.),
                top_right: (21.5, 10.),
                bottom_right: (18.5, 19.),
                bottom_left: (3.5, 19.),
            }
        );
    }
}
