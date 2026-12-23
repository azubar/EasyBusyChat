use crate::calls::{CallRequest, START_CALL_ACTION};
use crate::chat_ops::{ChatOpError, ChatOpKind, ChatOpRequest};
use crate::contact_identity::{normalize_identity, NormalizedIdentity};
use crate::draft::{DraftError, DraftRequest, GET_UNREAD_COUNTS_ACTION, SET_DRAFT_ACTION};
use crate::token_refresh::{
    refresh_auth_error_event, RefreshCredentials, REFRESH_ACCESS_TOKEN_ACTION,
    SET_REFRESH_TOKEN_ACTION,
};
use crate::web_plugin_settings::{parse_patch, WebPluginSettingsPatch};
use crate::webhook::{WebhookError, WebhookMethod, WebhookRequest};
use crate::worker::{EnqueueError, RuntimeConfig, SharedState, WorkerAction, WorkerHandle};
use native_api_1c::native_api_1c_core::ffi::connection::Connection;
use native_api_1c::native_api_1c_macro::AddIn;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// The UI reads pipe frames of at most 1 MiB (ipc.rs). Local limits leave 64 KiB for the
/// command envelope, so oversize input fails here with its own code, not `pipe_write_failed`.
const MAX_IPC_FRAME: usize = 1024 * 1024;
const MAX_JSON_PAYLOAD: usize = MAX_IPC_FRAME - 64 * 1024;
const MAX_SCRIPT_PAYLOAD: usize = MAX_JSON_PAYLOAD;
const MAX_NOTIFICATION_PAYLOAD: usize = 64 * 1024;
const MAX_OPEN_CHAT_ACCOUNT_ID: usize = 100;
const MAX_OPEN_CHAT_CHAT_ID: usize = 256;

/// Provider names as the chat service and its web plugin know them (ChatProviderSource);
/// the index is the numeric enum value.
const PROVIDERS: [&str; 14] = [
    "",
    "TelegramBot",
    "Instagram",
    "Telegram",
    "Facebook",
    "ViberBot",
    "WhatsApp",
    "WebChat",
    "EchatViber",
    "WhatsAppPersonal",
    "ViberBusiness",
    "ViberPersonal",
    // 0.8.0. TikTok contacts are usernames (pass "@name" for an all-digit username).
    "TikTok",
    "Signal",
];

/// Accepts any letter case or the numeric enum value and returns the canonical name, so the
/// API path, contact matching and the plugin's chatOpened event all compare the same value.
pub(crate) fn canonical_provider(provider: &str) -> Option<&'static str> {
    let provider = provider.trim();
    if let Ok(index) = provider.parse::<usize>() {
        return PROVIDERS
            .get(index)
            .copied()
            .filter(|name| !name.is_empty());
    }
    PROVIDERS
        .iter()
        .copied()
        .find(|name| !name.is_empty() && name.eq_ignore_ascii_case(provider))
}

fn normalize_company_id(company_id: &str) -> Result<String, &'static str> {
    let value = company_id.trim();
    if value.is_empty() {
        return Err("companyId must not be empty");
    }
    if value.len() > 100 {
        return Err("companyId exceeds 100 characters");
    }
    if !value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err("companyId contains disallowed characters");
    }
    Ok(value.to_string())
}

fn parse_json_payload(json: &str) -> Result<serde_json::Value, String> {
    if json.len() > MAX_JSON_PAYLOAD {
        return Err("JSON payload exceeds 960 KiB".to_string());
    }
    serde_json::from_str(json).map_err(|error| format!("Invalid JSON payload: {error}"))
}

const MAX_CHAT_MENU_ACTIONS: usize = 20;
const MAX_CHAT_MENU_ACTION_ID: usize = 64;
const MAX_CHAT_MENU_ACTION_LABEL: usize = 200;
const MAX_CHAT_MENU_ACTION_DESCRIPTION: usize = 500;
const MAX_CHAT_MENU_ACTION_HTML_ICON: usize = 8192;
const MAX_CHAT_MENU_ACTION_HTML_CLASS: usize = 200;
const MAX_CHAT_MENU_ACTION_HTML_ID: usize = 100;
const MAX_CHAT_MENU_ACTION_SERVER_STATE: usize = 16384;
/// Ids that the frontend knows; they get its Ukrainian default label/description.
const STANDARD_CHAT_MENU_ACTION_IDS: [&str; 4] = [
    "view_contact",
    "create_contact",
    "link_contact",
    "create_opportunity",
];
const CHAT_MENU_ACTION_VARIANTS: [&str; 6] = [
    "default",
    "destructive",
    "outline",
    "secondary",
    "ghost",
    "link",
];
const CHAT_MENU_ACTION_FIELDS: [&str; 8] = [
    "id",
    "label",
    "description",
    "htmlIcon",
    "variant",
    "htmlClass",
    "htmlId",
    "serverState",
];

/// Validates a chat menu action list (contract 0.7.0 §1) and returns it unchanged.
///
/// Since 0.7.0 any action id is allowed: 1C decides which actions it shows and handles the
/// resulting `chat_action` itself, so the former whitelist of four ids is gone. Instead the
/// whole descriptor is validated strictly (sizes, character sets, variants, unknown fields),
/// because the frontend renders label/htmlIcon/htmlClass/htmlId inside the plugin. The error
/// code stays `invalid_chat_menu_actions` so existing 1C error handling keeps working.
fn parse_chat_menu_actions(json: &str) -> Result<serde_json::Value, String> {
    let value = parse_json_payload(json)?;
    let actions = value
        .as_array()
        .ok_or_else(|| "Chat menu actions must be a JSON array".to_string())?;
    if actions.len() > MAX_CHAT_MENU_ACTIONS {
        return Err(format!(
            "Chat menu actions must contain at most {MAX_CHAT_MENU_ACTIONS} items"
        ));
    }
    let mut added_ids: Vec<&str> = Vec::with_capacity(actions.len());
    for (index, action) in actions.iter().enumerate() {
        let id = validate_chat_menu_action(action)
            .map_err(|error| format!("Chat menu action #{}: {error}", index + 1))?;
        if added_ids.contains(&id) {
            return Err(format!("Duplicate chat menu action id: {id}"));
        }
        added_ids.push(id);
    }
    Ok(value)
}

/// Checks one descriptor and returns its id.
fn validate_chat_menu_action(action: &serde_json::Value) -> Result<&str, String> {
    use crate::web_plugin_settings::is_forbidden_control;
    let object = action
        .as_object()
        .ok_or_else(|| "must be a JSON object".to_string())?;
    if let Some(unknown) = object
        .keys()
        .find(|key| !CHAT_MENU_ACTION_FIELDS.contains(&key.as_str()))
    {
        return Err(format!("unknown field {unknown}"));
    }
    let text = |field: &str, max: usize, allow_newlines: bool| -> Result<Option<&str>, String> {
        let Some(value) = object.get(field) else {
            return Ok(None);
        };
        let text = value
            .as_str()
            .ok_or_else(|| format!("{field} must be a string"))?;
        if text.chars().count() > max {
            return Err(format!("{field} exceeds {max} characters"));
        }
        if text.chars().any(|character| {
            is_forbidden_control(character)
                && !(allow_newlines && matches!(character, '\n' | '\r' | '\t'))
        }) {
            return Err(format!("{field} contains control characters"));
        }
        Ok(Some(text))
    };

    let id =
        text("id", MAX_CHAT_MENU_ACTION_ID, false)?.ok_or_else(|| "id is required".to_string())?;
    if id.is_empty()
        || !id.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | ':' | '-')
        })
    {
        return Err("id must contain 1..64 characters A-Z a-z 0-9 _ . : -".to_string());
    }

    let label = text("label", MAX_CHAT_MENU_ACTION_LABEL, false)?;
    text("description", MAX_CHAT_MENU_ACTION_DESCRIPTION, false)?;
    let html_icon = text("htmlIcon", MAX_CHAT_MENU_ACTION_HTML_ICON, true)?;
    if !STANDARD_CHAT_MENU_ACTION_IDS.contains(&id) {
        match label {
            None => return Err(format!("label is required for custom action id {id}")),
            Some("") if html_icon.is_none_or(str::is_empty) => {
                return Err(format!(
                    "label may be empty only together with htmlIcon (action id {id})"
                ));
            }
            _ => {}
        }
    }

    if let Some(variant) = text("variant", usize::MAX, false)? {
        if !CHAT_MENU_ACTION_VARIANTS.contains(&variant) {
            return Err(format!(
                "variant must be one of {}",
                CHAT_MENU_ACTION_VARIANTS.join(", ")
            ));
        }
    }
    if let Some(class) = text("htmlClass", MAX_CHAT_MENU_ACTION_HTML_CLASS, false)? {
        if !class.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | ' ')
        }) {
            return Err("htmlClass may contain only A-Z a-z 0-9 _ - and spaces".to_string());
        }
    }
    if let Some(html_id) = text("htmlId", MAX_CHAT_MENU_ACTION_HTML_ID, false)? {
        let mut characters = html_id.chars();
        if !characters
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic())
            || !characters.all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | ':' | '.')
            })
        {
            return Err(
                "htmlId must start with a letter and contain 1..100 characters A-Z a-z 0-9 _ - : ."
                    .to_string(),
            );
        }
    }
    if let Some(state) = object.get("serverState") {
        // Nesting depth is already bounded by the JSON parser's recursion limit.
        let size = serde_json::to_vec(state)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if size > MAX_CHAT_MENU_ACTION_SERVER_STATE {
            return Err(format!(
                "serverState exceeds {MAX_CHAT_MENU_ACTION_SERVER_STATE} bytes when serialized"
            ));
        }
    }
    Ok(id)
}

/// Init and SetAccessToken: 1 byte..960 KiB, not blank, no control characters. The UI
/// refuses a blank token, and the worker stores the token before sending it, so a refused
/// rotation would otherwise replace the stored one. The token is never echoed.
fn validate_access_token(access_token: &str) -> Result<(), &'static str> {
    if access_token.is_empty()
        || access_token.len() > MAX_JSON_PAYLOAD
        || access_token.chars().any(char::is_control)
    {
        return Err("accessToken must contain 1 byte..960 KiB");
    }
    if access_token.trim().is_empty() {
        return Err("accessToken must not be blank");
    }
    Ok(())
}

/// Size of `value` as sent in a pipe frame (JSON escaping can grow a string up to 6 times).
fn serialized_len(value: &serde_json::Value) -> usize {
    serde_json::to_string(value).map_or(usize::MAX, |text| text.len())
}

#[derive(AddIn)]
pub struct EasyBusyChatAddIn {
    #[add_in_done]
    lifecycle_done: fn(&mut Self),
    instance_id: u64,
    #[add_in_con]
    connection: Arc<Option<&'static Connection>>,

    #[add_in_prop(ty = Str, name = "Version", name_ru = "Версия", readable)]
    pub version: String,

    #[add_in_prop(ty = Bool, name = "IsConnected", name_ru = "Подключено", readable, getter = "Self::connected_value")]
    pub is_connected: bool,

    #[add_in_prop(ty = Str, name = "LastError", name_ru = "ПоследняяОшибка", readable, getter = "Self::error_value")]
    pub last_error: String,

    #[add_in_prop(
        ty = Str,
        name = "LastOperationId",
        name_ru = "ИдентификаторПоследнейОперации",
        readable
    )]
    pub last_operation_id: String,

    #[add_in_func(name = "Init", name_ru = "Инициализация")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub init_component: fn(&mut Self, String, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "Open", name_ru = "Открыть")]
    #[returns(ty = Bool, result)]
    pub open: fn(&mut Self) -> Result<bool, ()>,

    #[add_in_func(name = "BeginOpen", name_ru = "НачатьОткрытие")]
    #[returns(ty = Str)]
    pub begin_open: fn(&mut Self) -> String,

    #[add_in_func(name = "Close", name_ru = "Закрыть")]
    pub close: fn(&mut Self),

    #[add_in_func(name = "BeginClose", name_ru = "НачатьЗакрытие")]
    #[returns(ty = Str)]
    pub begin_close: fn(&mut Self) -> String,

    #[add_in_func(name = "Navigate", name_ru = "Навигация")]
    #[arg(ty = Str)]
    pub navigate: fn(&mut Self, String),

    #[add_in_func(name = "BeginNavigate", name_ru = "НачатьНавигацию")]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_navigate: fn(&mut Self, String) -> String,

    #[add_in_func(name = "PostMessage", name_ru = "ОтправитьСообщение")]
    #[arg(ty = Str)]
    pub post_message: fn(&mut Self, String),

    #[add_in_func(name = "BeginPostMessage", name_ru = "НачатьОтправкуСообщения")]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_post_message: fn(&mut Self, String) -> String,

    #[add_in_func(name = "ExecuteScript", name_ru = "ВыполнитьСкрипт")]
    #[arg(ty = Str)]
    pub execute_script: fn(&mut Self, String),

    #[add_in_func(name = "BeginExecuteScript", name_ru = "НачатьВыполнениеСкрипта")]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_execute_script: fn(&mut Self, String) -> String,

    #[add_in_func(name = "Resize", name_ru = "ИзменитьРазмер")]
    #[arg(ty = Int)]
    #[arg(ty = Int)]
    #[arg(ty = Int)]
    #[arg(ty = Int)]
    pub resize: fn(&mut Self, i32, i32, i32, i32),

    #[add_in_func(name = "BeginResize", name_ru = "НачатьИзменениеРазмера")]
    #[arg(ty = Int)]
    #[arg(ty = Int)]
    #[arg(ty = Int)]
    #[arg(ty = Int)]
    #[returns(ty = Str)]
    pub begin_resize: fn(&mut Self, i32, i32, i32, i32) -> String,

    #[add_in_func(name = "Ping", name_ru = "Пинг")]
    #[returns(ty = Str)]
    pub ping: fn(&Self) -> String,

    #[add_in_func(name = "GetLastEvent", name_ru = "ПолучитьПоследнееСобытие")]
    #[returns(ty = Str)]
    pub get_last_event: fn(&mut Self) -> String,

    #[add_in_func(name = "GetOperationStatus", name_ru = "ПолучитьСтатусОперации")]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub get_operation_status: fn(&mut Self, String) -> String,

    #[add_in_func(name = "CancelOperation", name_ru = "ОтменитьОперацию")]
    #[arg(ty = Str)]
    #[returns(ty = Bool)]
    pub cancel_operation: fn(&mut Self, String) -> bool,

    #[add_in_func(name = "GetConnectionState", name_ru = "ПолучитьСостояниеПодключения")]
    #[returns(ty = Str)]
    pub get_connection_state: fn(&mut Self) -> String,

    #[add_in_func(
        name = "GetDroppedEventCount",
        name_ru = "ПолучитьЧислоПотерянныхСобытий"
    )]
    #[returns(ty = Str)]
    pub get_dropped_event_count: fn(&Self) -> String,

    #[add_in_func(name = "SetPushEventsEnabled", name_ru = "УстановитьPushСобытия")]
    #[arg(ty = Bool)]
    pub set_push_events_enabled: fn(&mut Self, bool),

    #[add_in_func(name = "SetChatMenuActions", name_ru = "УстановитьМенюДействийЧата")]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub set_chat_menu_actions: fn(&mut Self, String) -> Result<bool, ()>,

    #[add_in_func(
        name = "SetWebPluginSettings",
        name_ru = "УстановитьНастройкиВебПлагина"
    )]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub set_web_plugin_settings: fn(&mut Self, String) -> Result<bool, ()>,

    #[add_in_func(name = "ShowTestNotification", name_ru = "ПоказатьТестовоеУведомление")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    pub show_test_notification: fn(&mut Self, String, String),

    #[add_in_func(
        name = "BeginShowTestNotification",
        name_ru = "НачатьПоказТестовогоУведомления"
    )]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_show_test_notification: fn(&mut Self, String, String) -> String,

    #[add_in_func(name = "MuteNotifications", name_ru = "ОтключитьУведомления")]
    #[arg(ty = Bool)]
    pub mute_notifications: fn(&mut Self, bool),

    #[add_in_func(
        name = "BeginMuteNotifications",
        name_ru = "НачатьИзменениеУведомлений"
    )]
    #[arg(ty = Bool)]
    #[returns(ty = Str)]
    pub begin_mute_notifications: fn(&mut Self, bool) -> String,

    #[add_in_func(name = "OpenChat", name_ru = "ОткрытьЧат")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub open_chat: fn(&mut Self, String, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginOpenChat", name_ru = "НачатьОткрытиеЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_open_chat: fn(&mut Self, String, String, String) -> String,

    #[add_in_func(name = "EnsureContact", name_ru = "ПолучитьИлиСоздатьКонтакт")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Bool, result)]
    pub ensure_contact: fn(&mut Self, String, String, String, String) -> Result<bool, ()>,

    #[add_in_func(
        name = "BeginEnsureContact",
        name_ru = "НачатьПолучениеИлиСозданиеКонтакта"
    )]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Str)]
    pub begin_ensure_contact: fn(&mut Self, String, String, String, String) -> String,

    #[add_in_func(name = "OpenChatByIdentity", name_ru = "ОткрытьЧатПоКонтакту")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str, default = "")]
    #[arg(ty = Int, default = 0)]
    #[returns(ty = Bool, result)]
    #[allow(clippy::type_complexity)]
    pub open_chat_by_identity:
        fn(&mut Self, String, String, String, String, i32) -> Result<bool, ()>,

    #[add_in_func(
        name = "BeginOpenChatByIdentity",
        name_ru = "НачатьОткрытиеЧатаПоКонтакту"
    )]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str, default = "")]
    #[arg(ty = Int, default = 0)]
    #[returns(ty = Str)]
    pub begin_open_chat_by_identity: fn(&mut Self, String, String, String, String, i32) -> String,

    #[add_in_func(name = "SetAccessToken", name_ru = "УстановитьТокенДоступа")]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub set_access_token: fn(&mut Self, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginSetAccessToken", name_ru = "НачатьУстановкуТокенаДоступа")]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_set_access_token: fn(&mut Self, String) -> String,

    #[add_in_func(name = "GetWebhook", name_ru = "ПолучитьВебхук")]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Bool, result)]
    pub get_webhook: fn(&mut Self, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginGetWebhook", name_ru = "НачатьПолучениеВебхука")]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Str)]
    pub begin_get_webhook: fn(&mut Self, String) -> String,

    #[add_in_func(name = "SetWebhook", name_ru = "УстановитьВебхук")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Bool, result)]
    pub set_webhook: fn(&mut Self, String, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginSetWebhook", name_ru = "НачатьУстановкуВебхука")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Str)]
    pub begin_set_webhook: fn(&mut Self, String, String, String) -> String,

    #[add_in_func(name = "DeleteWebhook", name_ru = "УдалитьВебхук")]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Bool, result)]
    pub delete_webhook: fn(&mut Self, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginDeleteWebhook", name_ru = "НачатьУдалениеВебхука")]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Str)]
    pub begin_delete_webhook: fn(&mut Self, String) -> String,

    #[add_in_func(name = "GetUnreadCounts", name_ru = "ПолучитьКоличествоНепрочитанных")]
    #[returns(ty = Bool, result)]
    pub get_unread_counts: fn(&mut Self) -> Result<bool, ()>,

    #[add_in_func(
        name = "BeginGetUnreadCounts",
        name_ru = "НачатьПолучениеКоличестваНепрочитанных"
    )]
    #[returns(ty = Str)]
    pub begin_get_unread_counts: fn(&mut Self) -> String,

    #[add_in_func(name = "SetDraft", name_ru = "УстановитьЧерновик")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub set_draft: fn(&mut Self, String, String, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginSetDraft", name_ru = "НачатьУстановкуЧерновика")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_set_draft: fn(&mut Self, String, String, String, String) -> String,

    #[add_in_func(name = "BeginStartCall", name_ru = "НачатьЗвонокПоЧату")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_start_call: fn(&mut Self, String, String, String, String) -> String,

    #[add_in_func(name = "GetChatMetadata", name_ru = "ПолучитьМетаданныеЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub get_chat_metadata: fn(&mut Self, String, String, String) -> Result<bool, ()>,

    #[add_in_func(
        name = "BeginGetChatMetadata",
        name_ru = "НачатьПолучениеМетаданныхЧата"
    )]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_get_chat_metadata: fn(&mut Self, String, String, String) -> String,

    #[add_in_func(name = "SetChatMetadata", name_ru = "УстановитьМетаданныеЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub set_chat_metadata: fn(&mut Self, String, String, String, String) -> Result<bool, ()>,

    #[add_in_func(
        name = "BeginSetChatMetadata",
        name_ru = "НачатьУстановкуМетаданныхЧата"
    )]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_set_chat_metadata: fn(&mut Self, String, String, String, String) -> String,

    #[add_in_func(name = "AssignChat", name_ru = "НазначитьЧат")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub assign_chat: fn(&mut Self, String, String, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginAssignChat", name_ru = "НачатьНазначениеЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_assign_chat: fn(&mut Self, String, String, String, String) -> String,

    #[add_in_func(name = "UnassignChat", name_ru = "СнятьНазначениеЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub unassign_chat: fn(&mut Self, String, String, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginUnassignChat", name_ru = "НачатьСнятиеНазначенияЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_unassign_chat: fn(&mut Self, String, String, String, String) -> String,

    #[add_in_func(name = "GetChatAssignment", name_ru = "ПолучитьНазначениеЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub get_chat_assignment: fn(&mut Self, String, String, String) -> Result<bool, ()>,

    #[add_in_func(
        name = "BeginGetChatAssignment",
        name_ru = "НачатьПолучениеНазначенияЧата"
    )]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_get_chat_assignment: fn(&mut Self, String, String, String) -> String,

    #[add_in_func(name = "AddChatTag", name_ru = "ДобавитьТегЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Bool, result)]
    #[allow(clippy::type_complexity)]
    pub add_chat_tag: fn(&mut Self, String, String, String, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginAddChatTag", name_ru = "НачатьДобавлениеТегаЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Str)]
    pub begin_add_chat_tag: fn(&mut Self, String, String, String, String, String) -> String,

    #[add_in_func(name = "RemoveChatTag", name_ru = "УдалитьТегЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub remove_chat_tag: fn(&mut Self, String, String, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginRemoveChatTag", name_ru = "НачатьУдалениеТегаЧата")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_remove_chat_tag: fn(&mut Self, String, String, String, String) -> String,

    #[add_in_func(name = "GetTags", name_ru = "ПолучитьТеги")]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Bool, result)]
    pub get_tags: fn(&mut Self, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginGetTags", name_ru = "НачатьПолучениеТегов")]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Str)]
    pub begin_get_tags: fn(&mut Self, String) -> String,

    #[add_in_func(name = "GetCompanyUsers", name_ru = "ПолучитьПользователейКомпании")]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Bool, result)]
    pub get_company_users: fn(&mut Self, String) -> Result<bool, ()>,

    #[add_in_func(
        name = "BeginGetCompanyUsers",
        name_ru = "НачатьПолучениеПользователейКомпании"
    )]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Str)]
    pub begin_get_company_users: fn(&mut Self, String) -> String,

    #[add_in_func(name = "MarkChatRead", name_ru = "ОтметитьЧатПрочитанным")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub mark_chat_read: fn(&mut Self, String, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "BeginMarkChatRead", name_ru = "НачатьОтметкуЧатаПрочитанным")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Str)]
    pub begin_mark_chat_read: fn(&mut Self, String, String, String) -> String,

    #[add_in_func(name = "SetRefreshToken", name_ru = "УстановитьТокенОбновления")]
    #[arg(ty = Str)]
    #[arg(ty = Str)]
    #[returns(ty = Bool, result)]
    pub set_refresh_token: fn(&mut Self, String, String) -> Result<bool, ()>,

    #[add_in_func(name = "RefreshAccessToken", name_ru = "ОбновитьТокенДоступа")]
    #[returns(ty = Bool, result)]
    pub refresh_access_token: fn(&mut Self) -> Result<bool, ()>,

    #[add_in_func(
        name = "BeginRefreshAccessToken",
        name_ru = "НачатьОбновлениеТокенаДоступа"
    )]
    #[returns(ty = Str)]
    pub begin_refresh_access_token: fn(&mut Self) -> String,

    #[add_in_func(name = "EnableLog", name_ru = "ВключитьЛог")]
    #[arg(ty = Str, default = "")]
    #[returns(ty = Bool, result)]
    pub enable_log: fn(&mut Self, String) -> Result<bool, ()>,

    #[add_in_func(name = "DisableLog", name_ru = "ОтключитьЛог")]
    pub disable_log: fn(&mut Self),

    initialized: bool,
    shared: Arc<SharedState>,
    worker: Option<WorkerHandle>,
}

impl Default for EasyBusyChatAddIn {
    fn default() -> Self {
        crate::logger::install();
        let shared = Arc::new(SharedState::new());
        let worker = WorkerHandle::start(shared.clone()).ok();
        let last_error = if worker.is_some() {
            String::new()
        } else {
            "Failed to start command worker".to_string()
        };
        shared.set_public_error(&last_error);

        static NEXT_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            lifecycle_done: Self::shutdown_component,
            instance_id: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
            connection: Arc::new(None),
            version: env!("CARGO_PKG_VERSION").to_string(),
            is_connected: false,
            last_error,
            last_operation_id: String::new(),
            init_component: Self::init_component_inner,
            open: Self::open_inner,
            begin_open: Self::begin_open_inner,
            close: Self::close_inner,
            begin_close: Self::begin_close_inner,
            navigate: Self::navigate_inner,
            begin_navigate: Self::begin_navigate_inner,
            post_message: Self::post_message_inner,
            begin_post_message: Self::begin_post_message_inner,
            execute_script: Self::execute_script_inner,
            begin_execute_script: Self::begin_execute_script_inner,
            resize: Self::resize_inner,
            begin_resize: Self::begin_resize_inner,
            ping: Self::ping_inner,
            get_last_event: Self::get_last_event_inner,
            get_operation_status: Self::get_operation_status_inner,
            cancel_operation: Self::cancel_operation_inner,
            get_connection_state: Self::get_connection_state_inner,
            get_dropped_event_count: Self::get_dropped_event_count_inner,
            set_push_events_enabled: Self::set_push_events_enabled_inner,
            set_chat_menu_actions: Self::set_chat_menu_actions_inner,
            set_web_plugin_settings: Self::set_web_plugin_settings_inner,
            show_test_notification: Self::show_test_notification_inner,
            begin_show_test_notification: Self::begin_show_test_notification_inner,
            mute_notifications: Self::mute_notifications_inner,
            begin_mute_notifications: Self::begin_mute_notifications_inner,
            open_chat: Self::open_chat_inner,
            begin_open_chat: Self::begin_open_chat_inner,
            ensure_contact: Self::ensure_contact_inner,
            begin_ensure_contact: Self::begin_ensure_contact_inner,
            open_chat_by_identity: Self::open_chat_by_identity_inner,
            begin_open_chat_by_identity: Self::begin_open_chat_by_identity_inner,
            set_access_token: Self::set_access_token_inner,
            begin_set_access_token: Self::begin_set_access_token_inner,
            get_webhook: Self::get_webhook_inner,
            begin_get_webhook: Self::begin_get_webhook_inner,
            set_webhook: Self::set_webhook_inner,
            begin_set_webhook: Self::begin_set_webhook_inner,
            delete_webhook: Self::delete_webhook_inner,
            begin_delete_webhook: Self::begin_delete_webhook_inner,
            get_unread_counts: Self::get_unread_counts_inner,
            begin_get_unread_counts: Self::begin_get_unread_counts_inner,
            set_draft: Self::set_draft_inner,
            begin_set_draft: Self::begin_set_draft_inner,
            begin_start_call: Self::begin_start_call_inner,
            get_chat_metadata: Self::get_chat_metadata_inner,
            begin_get_chat_metadata: Self::begin_get_chat_metadata_inner,
            set_chat_metadata: Self::set_chat_metadata_inner,
            begin_set_chat_metadata: Self::begin_set_chat_metadata_inner,
            assign_chat: Self::assign_chat_inner,
            begin_assign_chat: Self::begin_assign_chat_inner,
            unassign_chat: Self::unassign_chat_inner,
            begin_unassign_chat: Self::begin_unassign_chat_inner,
            get_chat_assignment: Self::get_chat_assignment_inner,
            begin_get_chat_assignment: Self::begin_get_chat_assignment_inner,
            add_chat_tag: Self::add_chat_tag_inner,
            begin_add_chat_tag: Self::begin_add_chat_tag_inner,
            remove_chat_tag: Self::remove_chat_tag_inner,
            begin_remove_chat_tag: Self::begin_remove_chat_tag_inner,
            get_tags: Self::get_tags_inner,
            begin_get_tags: Self::begin_get_tags_inner,
            get_company_users: Self::get_company_users_inner,
            begin_get_company_users: Self::begin_get_company_users_inner,
            mark_chat_read: Self::mark_chat_read_inner,
            begin_mark_chat_read: Self::begin_mark_chat_read_inner,
            set_refresh_token: Self::set_refresh_token_inner,
            refresh_access_token: Self::refresh_access_token_inner,
            begin_refresh_access_token: Self::begin_refresh_access_token_inner,
            enable_log: Self::enable_log_inner,
            disable_log: Self::disable_log_inner,
            initialized: false,
            shared,
            worker,
        }
    }
}

impl EasyBusyChatAddIn {
    fn connected_value(&self) -> bool {
        self.shared.connected.load(Ordering::Acquire)
    }
    fn error_value(&self) -> String {
        self.shared.last_error.read().clone()
    }
    fn shutdown_component(&mut self) {
        self.shared.set_push_events_enabled(false);
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown();
        }
        self.connection = Arc::new(None);
        self.initialized = false;
    }

    fn init_component_inner(
        &mut self,
        api_base_url: String,
        company_id: String,
        access_token: String,
    ) -> Result<bool, ()> {
        let company_id = match normalize_company_id(&company_id) {
            Ok(value) => value,
            Err(error) => return Ok(self.reject_local("init", "invalid_company_id", error)),
        };
        let api_base_url = api_base_url.trim().to_string();
        if api_base_url.trim_end_matches('/') != "https://api.easy-busy.cloud" {
            return Ok(self.reject_local(
                "init",
                "invalid_api_base_url",
                "This frontend supports only https://api.easy-busy.cloud",
            ));
        }
        if let Err(error) = validate_access_token(&access_token) {
            return Ok(self.reject_local("init", "invalid_access_token", error));
        }

        let pipe_name = format!(
            r"\\.\pipe\EasyBusyChat-{}-{}-{}",
            company_id,
            std::process::id(),
            self.instance_id
        );
        // A new Init is a new authentication context: SetRefreshToken must follow it. The lock
        // keeps the worker from starting the new UI with the credentials of the old one.
        let shared = self.shared.clone();
        let mut credentials = shared.refresh_credentials.write();
        let accepted = self.enqueue(
            "configure",
            WorkerAction::Configure(RuntimeConfig {
                api_base_url,
                company_id,
                access_token,
                pipe_name,
                connection: self.connection.clone(),
                chat_menu_actions: None,
            }),
        );
        self.initialized = accepted;
        if accepted {
            *credentials = None;
        }
        Ok(accepted)
    }

    fn open_inner(&mut self) -> Result<bool, ()> {
        let operation_id = self.begin_open_inner();
        Ok(self.operation_was_queued(&operation_id))
    }

    fn begin_open_inner(&mut self) -> String {
        if !self.initialized {
            self.reject_local("open", "not_initialized", "Call Init before Open");
            return self.last_operation_id.clone();
        }
        self.enqueue_id("open", WorkerAction::Open)
    }

    fn close_inner(&mut self) {
        self.begin_close_inner();
    }

    fn begin_close_inner(&mut self) -> String {
        self.enqueue_id("close", WorkerAction::Close)
    }

    fn set_chat_menu_actions_inner(&mut self, json: String) -> Result<bool, ()> {
        if !self.initialized {
            return Ok(self.reject_local(
                "setChatMenuActions",
                "not_initialized",
                "Call Init before SetChatMenuActions",
            ));
        }
        let actions = match parse_chat_menu_actions(&json) {
            Ok(value) => value,
            Err(error) => {
                return Ok(self.reject_local(
                    "setChatMenuActions",
                    "invalid_chat_menu_actions",
                    &error,
                ));
            }
        };
        Ok(self.enqueue(
            "setChatMenuActions",
            WorkerAction::SetChatMenuActions(actions),
        ))
    }

    fn set_web_plugin_settings_inner(&mut self, json: String) -> Result<bool, ()> {
        const ACTION: &str = "setWebPluginSettings";
        if !self.initialized {
            return Ok(self.reject_local(
                ACTION,
                "not_initialized",
                "Call Init before SetWebPluginSettings",
            ));
        }
        let patch = match parse_patch(&json) {
            Ok(patch) => patch,
            Err(error) => {
                return Ok(self.reject_local(ACTION, "invalid_web_plugin_settings", &error));
            }
        };
        Ok(self.update_web_plugin_settings(ACTION, patch))
    }

    /// Merges a validated patch into the instance settings and queues delivery to the UI.
    /// The merge is committed only if the command was accepted, under the same lock, so the
    /// worker never sends a state that the caller was told was rejected.
    fn update_web_plugin_settings(&mut self, action: &str, patch: WebPluginSettingsPatch) -> bool {
        let shared = self.shared.clone();
        let mut settings = shared.web_plugin_settings.write();
        let next = settings.merged(&patch);
        let accepted = self.enqueue(action, WorkerAction::ApplyWebPluginSettings);
        if accepted {
            *settings = next;
        }
        accepted
    }

    fn navigate_inner(&mut self, hash_or_url: String) {
        self.begin_navigate_inner(hash_or_url);
    }

    fn begin_navigate_inner(&mut self, hash_or_url: String) -> String {
        if hash_or_url.is_empty() || hash_or_url.len() > 4096 {
            self.reject_local(
                "navigate",
                "invalid_navigation",
                "Navigation value must contain 1..4096 characters",
            );
            return self.last_operation_id.clone();
        }
        self.enqueue_id("navigate", WorkerAction::Navigate { hash: hash_or_url })
    }

    fn post_message_inner(&mut self, json: String) {
        self.begin_post_message_inner(json);
    }

    fn begin_post_message_inner(&mut self, json: String) -> String {
        let payload = match parse_json_payload(&json) {
            Ok(payload) => payload,
            Err(error) => {
                self.reject_local("postMessage", "invalid_json", &error);
                return self.last_operation_id.clone();
            }
        };
        let Some(worker) = self.worker.as_ref() else {
            self.reject_worker_stopped("postMessage");
            return self.last_operation_id.clone();
        };
        // Replies to chat actions must not wait behind a long open/resolve operation.
        let queued = worker.enqueue_post_message(payload);
        self.accept_queued(queued);
        self.last_operation_id.clone()
    }

    fn execute_script_inner(&mut self, script: String) {
        self.begin_execute_script_inner(script);
    }

    fn begin_execute_script_inner(&mut self, script: String) -> String {
        let payload = (!script.is_empty() && script.len() <= MAX_SCRIPT_PAYLOAD)
            .then(|| serde_json::json!({ "script": script }))
            .filter(|payload| serialized_len(payload) <= MAX_SCRIPT_PAYLOAD);
        let Some(payload) = payload else {
            self.reject_local(
                "executeScript",
                "invalid_script",
                "Script must contain 1 byte..960 KiB after JSON escaping",
            );
            return self.last_operation_id.clone();
        };
        self.enqueue_id(
            "executeScript",
            WorkerAction::Send {
                action: "executeScript",
                payload: Some(payload),
            },
        )
    }

    fn resize_inner(&mut self, left: i32, top: i32, width: i32, height: i32) {
        self.begin_resize_inner(left, top, width, height);
    }

    fn begin_resize_inner(&mut self, left: i32, top: i32, width: i32, height: i32) -> String {
        if width <= 0 || height <= 0 {
            self.reject_local(
                "resize",
                "invalid_size",
                "Resize width and height must be positive",
            );
            return self.last_operation_id.clone();
        }
        self.enqueue_id(
            "resize",
            WorkerAction::Send {
                action: "resize",
                payload: Some(serde_json::json!({
                    "left": left,
                    "top": top,
                    "width": width,
                    "height": height,
                })),
            },
        )
    }

    fn ping_inner(&self) -> String {
        "pong".to_string()
    }

    fn get_last_event_inner(&mut self) -> String {
        self.refresh_legacy_snapshot();
        self.shared.events.pop().unwrap_or_default()
    }

    fn get_operation_status_inner(&mut self, operation_id: String) -> String {
        self.refresh_legacy_snapshot();
        self.shared.operations.status_json(operation_id.trim())
    }

    fn cancel_operation_inner(&mut self, operation_id: String) -> bool {
        let cancelled = self.shared.cancel_operation(operation_id.trim());
        self.refresh_legacy_snapshot();
        cancelled
    }

    fn get_connection_state_inner(&mut self) -> String {
        self.refresh_legacy_snapshot();
        self.shared.connection_state_json()
    }

    fn get_dropped_event_count_inner(&self) -> String {
        self.shared.events.dropped_count().to_string()
    }

    fn set_push_events_enabled_inner(&mut self, enabled: bool) {
        self.shared.set_push_events_enabled(enabled);
        self.refresh_legacy_snapshot();
    }

    fn show_test_notification_inner(&mut self, title: String, text: String) {
        self.begin_show_test_notification_inner(title, text);
    }

    fn begin_show_test_notification_inner(&mut self, title: String, text: String) -> String {
        let payload = serde_json::json!({ "title": title, "text": text });
        if serialized_len(&payload) > MAX_NOTIFICATION_PAYLOAD {
            self.reject_local(
                "showNotification",
                "invalid_json",
                "Notification title and text must not exceed 64 KiB after JSON escaping",
            );
            return self.last_operation_id.clone();
        }
        self.enqueue_id(
            "showNotification",
            WorkerAction::Send {
                action: "showNotification",
                payload: Some(payload),
            },
        )
    }

    fn mute_notifications_inner(&mut self, mute: bool) {
        self.begin_mute_notifications_inner(mute);
    }

    fn begin_mute_notifications_inner(&mut self, mute: bool) -> String {
        // Same state as SetWebPluginSettings({"muted": ...}).
        self.update_web_plugin_settings("mute", WebPluginSettingsPatch::muted(mute));
        self.last_operation_id.clone()
    }

    fn open_chat_inner(
        &mut self,
        account_id: String,
        provider: String,
        chat_id: String,
    ) -> Result<bool, ()> {
        let operation_id = self.begin_open_chat_inner(account_id, provider, chat_id);
        Ok(self.operation_was_queued(&operation_id))
    }

    fn begin_open_chat_inner(
        &mut self,
        account_id: String,
        provider: String,
        chat_id: String,
    ) -> String {
        if !self.initialized {
            self.reject_local("openChat", "not_initialized", "Call Init before OpenChat");
            return self.last_operation_id.clone();
        }
        let (account_id, chat_id) = (account_id.trim().to_string(), chat_id.trim().to_string());
        if account_id.is_empty() || provider.trim().is_empty() || chat_id.is_empty() {
            self.reject_local(
                "openChat",
                "invalid_chat_selection",
                "accountId, provider and chatId must not be empty",
            );
            return self.last_operation_id.clone();
        }
        if account_id.chars().count() > MAX_OPEN_CHAT_ACCOUNT_ID
            || chat_id.chars().count() > MAX_OPEN_CHAT_CHAT_ID
        {
            self.reject_local(
                "openChat",
                "invalid_chat_selection",
                "accountId must not exceed 100 characters and chatId 256 characters",
            );
            return self.last_operation_id.clone();
        }
        let Some(provider) = canonical_provider(&provider).map(str::to_string) else {
            self.reject_local(
                "openChat",
                "invalid_provider",
                "provider must be a known chat provider name or number",
            );
            return self.last_operation_id.clone();
        };
        self.enqueue_id(
            "openChat",
            WorkerAction::OpenChat {
                account_id,
                provider,
                chat_id,
            },
        )
    }

    fn ensure_contact_inner(
        &mut self,
        provider: String,
        account_id: String,
        identity: String,
        contact_name: String,
    ) -> Result<bool, ()> {
        let operation_id =
            self.begin_ensure_contact_inner(provider, account_id, identity, contact_name);
        Ok(self.operation_was_queued(&operation_id))
    }

    fn begin_ensure_contact_inner(
        &mut self,
        provider: String,
        account_id: String,
        identity: String,
        contact_name: String,
    ) -> String {
        let Some((provider, account_id, identity, contact_name)) = self.validate_identity_request(
            "ensureContact",
            provider,
            account_id,
            identity,
            contact_name,
        ) else {
            return self.last_operation_id.clone();
        };

        self.enqueue_id(
            "ensureContact",
            WorkerAction::EnsureContact {
                provider,
                account_id,
                identity,
                contact_name,
            },
        )
    }

    fn open_chat_by_identity_inner(
        &mut self,
        provider: String,
        account_id: String,
        identity: String,
        contact_name: String,
        chat_type: i32,
    ) -> Result<bool, ()> {
        let operation_id = self.begin_open_chat_by_identity_inner(
            provider,
            account_id,
            identity,
            contact_name,
            chat_type,
        );
        Ok(self.operation_was_queued(&operation_id))
    }

    fn begin_open_chat_by_identity_inner(
        &mut self,
        provider: String,
        account_id: String,
        identity: String,
        contact_name: String,
        chat_type: i32,
    ) -> String {
        if chat_type != 0 {
            self.reject_local(
                "openChatByIdentity",
                "invalid_chat_type",
                "Only user chatType=0 is supported for phone/username identity",
            );
            return self.last_operation_id.clone();
        }
        let Some((provider, account_id, identity, contact_name)) = self.validate_identity_request(
            "openChatByIdentity",
            provider,
            account_id,
            identity,
            contact_name,
        ) else {
            return self.last_operation_id.clone();
        };

        self.enqueue_id(
            "openChatByIdentity",
            WorkerAction::OpenChatByIdentity {
                provider,
                account_id,
                identity,
                contact_name,
                chat_type,
            },
        )
    }

    fn validate_identity_request(
        &mut self,
        action: &str,
        provider: String,
        account_id: String,
        identity: String,
        contact_name: String,
    ) -> Option<(String, String, NormalizedIdentity, String)> {
        if !self.initialized {
            self.reject_local(action, "not_initialized", "Call Init before this operation");
            return None;
        }

        let Some(provider) = canonical_provider(&provider).map(str::to_string) else {
            self.reject_local(
                action,
                "invalid_provider",
                "provider must be a known chat provider name or number",
            );
            return None;
        };

        let account_id = account_id.trim().to_string();
        if account_id.is_empty()
            || account_id.len() > 100
            || !account_id.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
        {
            self.reject_local(
                action,
                "invalid_account_id",
                "accountId must contain 1..100 safe ASCII characters",
            );
            return None;
        }

        let identity = match normalize_identity(&identity) {
            Ok(identity) => identity,
            Err(error) => {
                self.reject_local(action, error.code, error.message);
                return None;
            }
        };

        if identity.identity_type == crate::contact_identity::IdentityType::Username
            && provider == "ViberPersonal"
        {
            self.reject_local(
                action,
                "invalid_identity",
                "ViberPersonal supports only phone identity",
            );
            return None;
        }

        let contact_name = contact_name.trim().to_string();
        if contact_name.chars().count() > 250 || contact_name.chars().any(char::is_control) {
            self.reject_local(
                action,
                "invalid_contact_name",
                "contactName must not exceed 250 characters or contain control characters",
            );
            return None;
        }

        Some((provider, account_id, identity, contact_name))
    }

    fn set_access_token_inner(&mut self, access_token: String) -> Result<bool, ()> {
        let operation_id = self.begin_set_access_token_inner(access_token);
        Ok(self.operation_was_queued(&operation_id))
    }

    fn begin_set_access_token_inner(&mut self, access_token: String) -> String {
        const ACTION: &str = "setAccessToken";
        if !self.initialized {
            self.reject_local(ACTION, "not_initialized", "Call Init before SetAccessToken");
            return self.last_operation_id.clone();
        }
        if let Err(error) = validate_access_token(&access_token) {
            self.reject_local(ACTION, "invalid_access_token", error);
            return self.last_operation_id.clone();
        }
        self.enqueue_id(ACTION, WorkerAction::SetAccessToken(access_token))
    }

    fn get_webhook_inner(&mut self, account_id: String) -> Result<bool, ()> {
        let operation_id = self.begin_get_webhook_inner(account_id);
        Ok(self.operation_was_queued(&operation_id))
    }

    fn begin_get_webhook_inner(&mut self, account_id: String) -> String {
        self.begin_webhook(WebhookMethod::Get, || WebhookRequest::get(&account_id))
    }

    fn set_webhook_inner(
        &mut self,
        account_id: String,
        url: String,
        bearer_token: String,
    ) -> Result<bool, ()> {
        let operation_id = self.begin_set_webhook_inner(account_id, url, bearer_token);
        Ok(self.operation_was_queued(&operation_id))
    }

    fn begin_set_webhook_inner(
        &mut self,
        account_id: String,
        url: String,
        bearer_token: String,
    ) -> String {
        self.begin_webhook(WebhookMethod::Post, || {
            WebhookRequest::set(&account_id, &url, &bearer_token)
        })
    }

    fn delete_webhook_inner(&mut self, account_id: String) -> Result<bool, ()> {
        let operation_id = self.begin_delete_webhook_inner(account_id);
        Ok(self.operation_was_queued(&operation_id))
    }

    fn begin_delete_webhook_inner(&mut self, account_id: String) -> String {
        self.begin_webhook(WebhookMethod::Delete, || {
            WebhookRequest::delete(&account_id)
        })
    }

    /// Init check first, then validation; error messages never contain the URL or token.
    fn begin_webhook(
        &mut self,
        method: WebhookMethod,
        request: impl FnOnce() -> Result<WebhookRequest, WebhookError>,
    ) -> String {
        let action = method.operation_action();
        if !self.initialized {
            self.reject_local(action, "not_initialized", "Call Init before this operation");
            return self.last_operation_id.clone();
        }
        match request() {
            Ok(request) => self.enqueue_id(action, WorkerAction::Webhook(request)),
            Err(error) => {
                self.reject_local(action, error.code, error.message);
                self.last_operation_id.clone()
            }
        }
    }

    fn get_unread_counts_inner(&mut self) -> Result<bool, ()> {
        let operation_id = self.begin_get_unread_counts_inner();
        Ok(self.operation_was_queued(&operation_id))
    }

    fn begin_get_unread_counts_inner(&mut self) -> String {
        if !self.initialized {
            self.reject_local(
                GET_UNREAD_COUNTS_ACTION,
                "not_initialized",
                "Call Init before this operation",
            );
            return self.last_operation_id.clone();
        }
        self.enqueue_id(GET_UNREAD_COUNTS_ACTION, WorkerAction::GetUnreadCounts)
    }

    fn set_draft_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        text: String,
    ) -> Result<bool, ()> {
        let operation_id = self.begin_set_draft_inner(provider, account_id, chat_id, text);
        Ok(self.operation_was_queued(&operation_id))
    }

    /// Init check first, then validation; error messages never contain the draft text.
    fn begin_set_draft_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        text: String,
    ) -> String {
        if !self.initialized {
            self.reject_local(
                SET_DRAFT_ACTION,
                "not_initialized",
                "Call Init before this operation",
            );
            return self.last_operation_id.clone();
        }
        match DraftRequest::new(&provider, &account_id, &chat_id, &text) {
            Ok(request) => self.enqueue_id(SET_DRAFT_ACTION, WorkerAction::SetDraft(request)),
            Err(DraftError { code, message }) => {
                self.reject_local(SET_DRAFT_ACTION, code, message);
                self.last_operation_id.clone()
            }
        }
    }

    fn begin_start_call_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        name: String,
    ) -> String {
        if !self.initialized {
            self.reject_local(
                START_CALL_ACTION,
                "not_initialized",
                "Call Init before this operation",
            );
            return self.last_operation_id.clone();
        }
        match CallRequest::new(&provider, &account_id, &chat_id, &name) {
            Ok(request) => self.enqueue_id(START_CALL_ACTION, WorkerAction::StartCall(request)),
            Err(DraftError { code, message }) => {
                self.reject_local(START_CALL_ACTION, code, message);
                self.last_operation_id.clone()
            }
        }
    }

    fn get_chat_metadata_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
    ) -> Result<bool, ()> {
        let id = self.begin_get_chat_metadata_inner(provider, account_id, chat_id);
        Ok(self.operation_was_queued(&id))
    }

    fn begin_get_chat_metadata_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
    ) -> String {
        self.begin_chat_op(ChatOpKind::GetMetadata, || {
            ChatOpRequest::get_metadata(&provider, &account_id, &chat_id)
        })
    }

    fn set_chat_metadata_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        metadata_json: String,
    ) -> Result<bool, ()> {
        let id = self.begin_set_chat_metadata_inner(provider, account_id, chat_id, metadata_json);
        Ok(self.operation_was_queued(&id))
    }

    /// Merge semantics: string values set keys, null deletes a key, other keys are kept.
    fn begin_set_chat_metadata_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        metadata_json: String,
    ) -> String {
        self.begin_chat_op(ChatOpKind::SetMetadata, || {
            ChatOpRequest::set_metadata(&provider, &account_id, &chat_id, &metadata_json)
        })
    }

    fn assign_chat_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        user_ids: String,
    ) -> Result<bool, ()> {
        let id = self.begin_assign_chat_inner(provider, account_id, chat_id, user_ids);
        Ok(self.operation_was_queued(&id))
    }

    fn begin_assign_chat_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        user_ids: String,
    ) -> String {
        self.begin_chat_op(ChatOpKind::Assign, || {
            ChatOpRequest::assign(&provider, &account_id, &chat_id, &user_ids)
        })
    }

    fn unassign_chat_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        user_ids: String,
    ) -> Result<bool, ()> {
        let id = self.begin_unassign_chat_inner(provider, account_id, chat_id, user_ids);
        Ok(self.operation_was_queued(&id))
    }

    fn begin_unassign_chat_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        user_ids: String,
    ) -> String {
        self.begin_chat_op(ChatOpKind::Unassign, || {
            ChatOpRequest::unassign(&provider, &account_id, &chat_id, &user_ids)
        })
    }

    fn get_chat_assignment_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
    ) -> Result<bool, ()> {
        let id = self.begin_get_chat_assignment_inner(provider, account_id, chat_id);
        Ok(self.operation_was_queued(&id))
    }

    fn begin_get_chat_assignment_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
    ) -> String {
        self.begin_chat_op(ChatOpKind::GetAssignment, || {
            ChatOpRequest::get_assignment(&provider, &account_id, &chat_id)
        })
    }

    fn add_chat_tag_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        tag: String,
        color: String,
    ) -> Result<bool, ()> {
        let id = self.begin_add_chat_tag_inner(provider, account_id, chat_id, tag, color);
        Ok(self.operation_was_queued(&id))
    }

    fn begin_add_chat_tag_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        tag: String,
        color: String,
    ) -> String {
        self.begin_chat_op(ChatOpKind::AddTag, || {
            ChatOpRequest::add_tag(&provider, &account_id, &chat_id, &tag, &color)
        })
    }

    fn remove_chat_tag_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        tag: String,
    ) -> Result<bool, ()> {
        let id = self.begin_remove_chat_tag_inner(provider, account_id, chat_id, tag);
        Ok(self.operation_was_queued(&id))
    }

    fn begin_remove_chat_tag_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
        tag: String,
    ) -> String {
        self.begin_chat_op(ChatOpKind::RemoveTag, || {
            ChatOpRequest::remove_tag(&provider, &account_id, &chat_id, &tag)
        })
    }

    fn get_tags_inner(&mut self, query: String) -> Result<bool, ()> {
        let id = self.begin_get_tags_inner(query);
        Ok(self.operation_was_queued(&id))
    }

    fn begin_get_tags_inner(&mut self, query: String) -> String {
        self.begin_chat_op(ChatOpKind::GetTags, || ChatOpRequest::get_tags(&query))
    }

    fn get_company_users_inner(&mut self, query: String) -> Result<bool, ()> {
        let id = self.begin_get_company_users_inner(query);
        Ok(self.operation_was_queued(&id))
    }

    fn begin_get_company_users_inner(&mut self, query: String) -> String {
        self.begin_chat_op(ChatOpKind::GetCompanyUsers, || {
            ChatOpRequest::get_company_users(&query)
        })
    }

    fn mark_chat_read_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
    ) -> Result<bool, ()> {
        let id = self.begin_mark_chat_read_inner(provider, account_id, chat_id);
        Ok(self.operation_was_queued(&id))
    }

    fn begin_mark_chat_read_inner(
        &mut self,
        provider: String,
        account_id: String,
        chat_id: String,
    ) -> String {
        self.begin_chat_op(ChatOpKind::MarkRead, || {
            ChatOpRequest::mark_read(&provider, &account_id, &chat_id)
        })
    }

    /// Init check first, then validation; error messages never echo metadata, tags or ids.
    fn begin_chat_op(
        &mut self,
        kind: ChatOpKind,
        request: impl FnOnce() -> Result<ChatOpRequest, ChatOpError>,
    ) -> String {
        let action = kind.action();
        if !self.initialized {
            self.reject_local(action, "not_initialized", "Call Init before this operation");
            return self.last_operation_id.clone();
        }
        match request() {
            Ok(request) => self.enqueue_id(action, WorkerAction::ChatOperation(request)),
            Err(ChatOpError { code, message }) => {
                self.reject_local(action, code, message);
                self.last_operation_id.clone()
            }
        }
    }

    /// Stores the refresh credentials in memory (synchronously) and hands them to a connected
    /// UI. An empty refreshToken clears them. Neither value is ever logged or returned.
    fn set_refresh_token_inner(
        &mut self,
        integration_client: String,
        refresh_token: String,
    ) -> Result<bool, ()> {
        if !self.initialized {
            return Ok(self.reject_local(
                SET_REFRESH_TOKEN_ACTION,
                "not_initialized",
                "Call Init before SetRefreshToken",
            ));
        }
        let credentials = match RefreshCredentials::parse(&integration_client, &refresh_token) {
            Ok(credentials) => credentials,
            Err(error) => {
                return Ok(self.reject_local(SET_REFRESH_TOKEN_ACTION, error.code, error.message));
            }
        };
        // Committed only if the command was accepted, like the web plugin settings.
        let shared = self.shared.clone();
        let mut stored = shared.refresh_credentials.write();
        let accepted = self.enqueue(SET_REFRESH_TOKEN_ACTION, WorkerAction::SyncRefreshToken);
        if accepted {
            *stored = credentials;
        }
        Ok(accepted)
    }

    fn refresh_access_token_inner(&mut self) -> Result<bool, ()> {
        let id = self.begin_refresh_access_token_inner();
        Ok(self.operation_was_queued(&id))
    }

    fn begin_refresh_access_token_inner(&mut self) -> String {
        if !self.initialized {
            self.reject_local(
                REFRESH_ACCESS_TOKEN_ACTION,
                "not_initialized",
                "Call Init before RefreshAccessToken",
            );
            return self.last_operation_id.clone();
        }
        if self.shared.refresh_credentials.read().is_none() {
            self.shared
                .events
                .push(refresh_auth_error_event("refresh_token_not_set"));
            self.reject_local(
                REFRESH_ACCESS_TOKEN_ACTION,
                "refresh_token_not_set",
                "Call SetRefreshToken before RefreshAccessToken",
            );
            return self.last_operation_id.clone();
        }
        self.enqueue_id(
            REFRESH_ACCESS_TOKEN_ACTION,
            WorkerAction::RefreshAccessToken,
        )
    }

    fn enable_log_inner(&mut self, log_file: String) -> Result<bool, ()> {
        let operation_id = self.enqueue_id("enableLog", WorkerAction::EnableLog(log_file));
        Ok(self.operation_was_queued(&operation_id))
    }

    fn disable_log_inner(&mut self) {
        self.enqueue_id("disableLog", WorkerAction::DisableLog);
    }

    fn enqueue_id(&mut self, action_name: &str, action: WorkerAction) -> String {
        self.enqueue(action_name, action);
        self.last_operation_id.clone()
    }

    fn enqueue(&mut self, action_name: &str, action: WorkerAction) -> bool {
        let Some(worker) = self.worker.as_ref() else {
            return self.reject_worker_stopped(action_name);
        };
        let queued = worker.enqueue(action_name, action);
        self.accept_queued(queued)
    }

    fn reject_worker_stopped(&mut self, action_name: &str) -> bool {
        self.reject_local(
            action_name,
            "worker_stopped",
            "Command worker is not running",
        )
    }

    fn accept_queued(&mut self, queued: Result<String, EnqueueError>) -> bool {
        let accepted = queued.is_ok();
        self.last_operation_id = queued.unwrap_or_else(|error| error.operation_id);
        self.refresh_legacy_snapshot();
        accepted
    }

    fn reject_local(&mut self, action: &str, code: &str, message: &str) -> bool {
        let operation_id = self
            .shared
            .operations
            .create(action, self.shared.generation.load(Ordering::Acquire));
        self.shared.operations.fail(&operation_id, code, message);
        self.shared.publish_operation_snapshot(&operation_id);
        self.shared.set_public_error(message);
        self.last_operation_id = operation_id;
        self.last_error = message.to_string();
        false
    }

    fn operation_was_queued(&self, operation_id: &str) -> bool {
        self.shared
            .operations
            .state(operation_id)
            .is_some_and(|state| {
                matches!(
                    state,
                    crate::operations::OperationState::Queued
                        | crate::operations::OperationState::Running
                        | crate::operations::OperationState::Completed
                )
            })
    }

    fn refresh_legacy_snapshot(&mut self) {
        self.is_connected = self.shared.connected.load(Ordering::Acquire);
        self.last_error = self.shared.last_error.read().clone();
    }
}

impl Drop for EasyBusyChatAddIn {
    fn drop(&mut self) {
        self.shutdown_component();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        normalize_company_id, parse_chat_menu_actions, parse_json_payload, EasyBusyChatAddIn,
    };

    #[test]
    fn company_id_validation_is_strict_instead_of_silently_rewriting() {
        assert_eq!(
            normalize_company_id("company-42_OK").unwrap(),
            "company-42_OK"
        );
        assert!(normalize_company_id("company/42").is_err());
        assert!(normalize_company_id(" ").is_err());
        assert!(normalize_company_id(&"a".repeat(101)).is_err());
    }

    #[test]
    fn unsupported_chat_type_is_rejected_before_queueing() {
        let mut component = EasyBusyChatAddIn::default();
        component.initialized = true;
        let operation_id = component.begin_open_chat_by_identity_inner(
            "telegram".to_string(),
            "account-1".to_string(),
            "+380501234567".to_string(),
            "Ivan".to_string(),
            2,
        );
        let snapshot = component.shared.operations.snapshot(&operation_id).unwrap();
        assert_eq!(snapshot.code, "invalid_chat_type");
        assert_eq!(snapshot.state, crate::operations::OperationState::Failed);
    }

    #[test]
    fn provider_is_canonicalized_from_any_case_or_enum_number() {
        assert_eq!(
            super::canonical_provider("viberpersonal"),
            Some("ViberPersonal")
        );
        assert_eq!(super::canonical_provider(" TELEGRAM "), Some("Telegram"));
        assert_eq!(super::canonical_provider("11"), Some("ViberPersonal"));
        assert_eq!(super::canonical_provider("signal"), Some("Signal"));
        assert_eq!(super::canonical_provider("13"), Some("Signal"));
        assert_eq!(super::canonical_provider("14"), None);
        assert_eq!(super::canonical_provider("0"), None);
        assert_eq!(super::canonical_provider("viber"), None);
    }

    #[test]
    fn identity_requests_reject_unknown_provider_viber_username_and_long_names() {
        let mut component = EasyBusyChatAddIn::default();
        component.initialized = true;
        let code =
            |component: &mut EasyBusyChatAddIn, provider: &str, identity: &str, name: String| {
                let id = component.begin_ensure_contact_inner(
                    provider.into(),
                    "account-1".into(),
                    identity.into(),
                    name,
                );
                component.shared.operations.snapshot(&id).unwrap().code
            };
        assert_eq!(
            code(&mut component, "viber", "+380501234567", String::new()),
            "invalid_provider"
        );
        assert_eq!(
            code(&mut component, "ViberPersonal", "@someone", String::new()),
            "invalid_identity"
        );
        assert_eq!(
            code(&mut component, "Telegram", "0501234567", String::new()),
            "invalid_phone"
        );
        // 250 Cyrillic characters are 500 bytes and must still be accepted by the length rule.
        assert_ne!(
            code(&mut component, "Telegram", "+380501234567", "Я".repeat(250)),
            "invalid_contact_name"
        );
        assert_eq!(
            code(&mut component, "Telegram", "+380501234567", "Я".repeat(251)),
            "invalid_contact_name"
        );
    }

    #[test]
    fn post_message_json_is_validated_before_enqueue() {
        assert_eq!(parse_json_payload(r#"{"ok":true}"#).unwrap()["ok"], true);
        assert!(parse_json_payload("not-json").is_err());
    }

    #[test]
    fn chat_menu_actions_keep_standard_ids_and_string_metadata() {
        let actions = parse_chat_menu_actions(
            r#"[
                {"id":"view_contact"},
                {"id":"create_opportunity","label":"Створити замовлення","description":"З картки чату"}
            ]"#,
        )
        .unwrap();

        assert_eq!(actions.as_array().unwrap().len(), 2);
        assert_eq!(actions[1]["label"], "Створити замовлення");
        assert_eq!(actions[1]["description"], "З картки чату");
        assert!(parse_chat_menu_actions(r#"{"id":"view_contact"}"#).is_err());
        assert!(
            parse_chat_menu_actions(r#"[{"id":"view_contact"},{"id":"view_contact"}]"#).is_err()
        );
        assert!(parse_chat_menu_actions(r#"[{"id":"view_contact","label":7}]"#).is_err());
    }

    #[test]
    fn chat_menu_actions_accept_custom_ids_and_full_descriptors_unchanged() {
        let json = r#"[
            {"id":"crm:invoice.create_1","label":"Рахунок","description":"Створити рахунок",
             "htmlIcon":"<svg viewBox=\"0 0 1 1\">\n\t<path d=\"M0\"/>\r\n</svg>","variant":"destructive",
             "htmlClass":"btn btn-primary_x","htmlId":"Act-1:x.y_z",
             "serverState":{"ref":"ab12","n":[1,2,{"deep":true}],"empty":null}},
            {"id":"icon_only","label":"","htmlIcon":"<b>i</b>"},
            {"id":"view_contact","label":""},
            {"id":"state_null","label":"x","serverState":null}
        ]"#;
        let actions = parse_chat_menu_actions(json).unwrap();
        assert_eq!(
            actions,
            serde_json::from_str::<serde_json::Value>(json).unwrap(),
            "forwarded unchanged"
        );
        for variant in [
            "default",
            "destructive",
            "outline",
            "secondary",
            "ghost",
            "link",
        ] {
            let json = format!(r#"[{{"id":"a","label":"A","variant":"{variant}"}}]"#);
            assert!(parse_chat_menu_actions(&json).is_ok(), "{variant}");
        }
        assert_eq!(
            parse_chat_menu_actions("[]").unwrap(),
            serde_json::json!([]),
            "an empty list clears the menu"
        );

        let max_items: Vec<serde_json::Value> = (0..20)
            .map(|index| serde_json::json!({"id": format!("a{index}"), "label": "A"}))
            .collect();
        assert!(parse_chat_menu_actions(&serde_json::Value::from(max_items).to_string()).is_ok());

        let boundary = serde_json::json!([{
            "id": "a".repeat(64),
            "label": "Я".repeat(200),
            "description": "Я".repeat(500),
            "htmlIcon": "Я".repeat(8192),
            "htmlClass": "c".repeat(200),
            "htmlId": format!("h{}", "1".repeat(99)),
            // 16384 bytes once serialized: two quotes plus 16382 characters.
            "serverState": "s".repeat(16382),
        }]);
        assert!(parse_chat_menu_actions(&boundary.to_string()).is_ok());
    }

    #[test]
    fn chat_menu_actions_reject_invalid_descriptors() {
        let too_many: Vec<serde_json::Value> = (0..21)
            .map(|index| serde_json::json!({"id": format!("a{index}"), "label": "A"}))
            .collect();
        let rejected = [
            serde_json::Value::from(too_many).to_string(),
            r#"[{"id":"a","label":"A"},{"id":"a","label":"B"}]"#.to_string(),
            r#"["view_contact"]"#.to_string(),
            r#"[null]"#.to_string(),
            r#"[{}]"#.to_string(),
            r#"[{"label":"A"}]"#.to_string(),
            r#"[{"id":null}]"#.to_string(),
            r#"[{"id":7,"label":"A"}]"#.to_string(),
            r#"[{"id":"","label":"A"}]"#.to_string(),
            r#"[{"id":"bad id","label":"A"}]"#.to_string(),
            r#"[{"id":"bad/id","label":"A"}]"#.to_string(),
            r#"[{"id":"дія","label":"A"}]"#.to_string(),
            format!(r#"[{{"id":"{}","label":"A"}}]"#, "a".repeat(65)),
            r#"[{"id":"custom"}]"#.to_string(),
            r#"[{"id":"custom","label":null}]"#.to_string(),
            r#"[{"id":"custom","label":""}]"#.to_string(),
            r#"[{"id":"custom","label":"","htmlIcon":""}]"#.to_string(),
            format!(r#"[{{"id":"a","label":"{}"}}]"#, "Я".repeat(201)),
            r#"[{"id":"a","label":"A\nB"}]"#.to_string(),
            r#"[{"id":"a","label":"A\u0000"}]"#.to_string(),
            r#"[{"id":"a","label":"A\u007f"}]"#.to_string(),
            format!(
                r#"[{{"id":"a","label":"A","description":"{}"}}]"#,
                "Я".repeat(501)
            ),
            r#"[{"id":"a","label":"A","description":"x\ty"}]"#.to_string(),
            r#"[{"id":"a","label":"A","description":5}]"#.to_string(),
            format!(
                r#"[{{"id":"a","label":"A","htmlIcon":"{}"}}]"#,
                "Я".repeat(8193)
            ),
            r#"[{"id":"a","label":"A","htmlIcon":"<b>\u0001</b>"}]"#.to_string(),
            r#"[{"id":"a","label":"A","htmlIcon":null}]"#.to_string(),
            r#"[{"id":"a","label":"A","variant":"primary"}]"#.to_string(),
            r#"[{"id":"a","label":"A","variant":"Default"}]"#.to_string(),
            r#"[{"id":"a","label":"A","variant":null}]"#.to_string(),
            r#"[{"id":"a","label":"A","htmlClass":"x\" onclick=\"y"}]"#.to_string(),
            r#"[{"id":"a","label":"A","htmlClass":"a;b"}]"#.to_string(),
            format!(
                r#"[{{"id":"a","label":"A","htmlClass":"{}"}}]"#,
                "c".repeat(201)
            ),
            r#"[{"id":"a","label":"A","htmlId":""}]"#.to_string(),
            r#"[{"id":"a","label":"A","htmlId":"1abc"}]"#.to_string(),
            r#"[{"id":"a","label":"A","htmlId":"a b"}]"#.to_string(),
            format!(
                r#"[{{"id":"a","label":"A","htmlId":"h{}"}}]"#,
                "1".repeat(100)
            ),
            serde_json::json!([{"id":"a","label":"A","serverState":"s".repeat(16383)}]).to_string(),
            r#"[{"id":"a","label":"A","onClick":"alert(1)"}]"#.to_string(),
            r#"[{"id":"a","label":"A","url":"https://example.com"}]"#.to_string(),
        ];
        for json in &rejected {
            let error = parse_chat_menu_actions(json).expect_err(json);
            assert!(!error.is_empty());
        }
    }

    #[test]
    fn invalid_chat_menu_actions_keep_their_error_code() {
        let mut component = initialized_component();
        assert!(!component
            .set_chat_menu_actions_inner(r#"[{"id":"custom"}]"#.into())
            .unwrap());
        let snapshot = component
            .shared
            .operations
            .snapshot(&component.last_operation_id)
            .unwrap();
        assert_eq!(snapshot.code, "invalid_chat_menu_actions");
        assert!(component
            .set_chat_menu_actions_inner(r#"[{"id":"crm.task","label":"Задача"}]"#.into())
            .unwrap());
    }

    fn snapshot_code(component: &EasyBusyChatAddIn, id: &str) -> String {
        component.shared.operations.snapshot(id).unwrap().code
    }

    #[test]
    fn set_access_token_requires_init_and_a_valid_token() {
        let mut component = EasyBusyChatAddIn::default();
        assert!(!component
            .set_access_token_inner("new-token".into())
            .unwrap());
        let id = component.last_operation_id.clone();
        assert_eq!(snapshot_code(&component, &id), "not_initialized");
        assert_eq!(
            component.shared.operations.snapshot(&id).unwrap().action,
            "setAccessToken"
        );

        let mut component = initialized_component();
        for token in [
            String::new(),
            "a\nb".to_string(),
            "x".repeat(1024 * 1024 + 1),
            "   ".to_string(),
        ] {
            let id = component.begin_set_access_token_inner(token.clone());
            assert_eq!(snapshot_code(&component, &id), "invalid_access_token");
            assert!(!component.error_value().contains("a\nb"));
        }
    }

    #[test]
    fn init_rejects_blank_access_token_like_set_access_token() {
        let mut component = EasyBusyChatAddIn::default();
        assert!(!component
            .init_component_inner(
                "https://api.easy-busy.cloud".into(),
                "company".into(),
                " \u{a0} ".into()
            )
            .unwrap());
        let id = component.last_operation_id.clone();
        assert_eq!(snapshot_code(&component, &id), "invalid_access_token");
        assert!(!component.initialized);
        assert!(super::validate_access_token(&"x".repeat(super::MAX_JSON_PAYLOAD)).is_ok());
        assert!(super::validate_access_token(&"x".repeat(super::MAX_JSON_PAYLOAD + 1)).is_err());
    }

    #[test]
    fn queued_init_cannot_be_cancelled() {
        // A real worker finishes `configure` at once, so the operations are created directly
        // and stay queued: nothing executes them.
        let mut component = EasyBusyChatAddIn::default();
        let operations = &component.shared.operations;
        let configure = operations.create("configure", 1);
        let navigate = operations.create("navigate", 1);
        let queued = crate::operations::OperationState::Queued;
        assert_eq!(operations.snapshot(&configure).unwrap().state, queued);

        assert!(!component.cancel_operation_inner(configure.clone()));
        assert_eq!(
            component
                .shared
                .operations
                .snapshot(&configure)
                .unwrap()
                .state,
            queued
        );
        // The same path does cancel any other queued operation.
        assert!(component.cancel_operation_inner(navigate.clone()));
        assert_eq!(
            component
                .shared
                .operations
                .snapshot(&navigate)
                .unwrap()
                .state,
            crate::operations::OperationState::Cancelled
        );
    }

    #[test]
    fn script_and_notification_sizes_leave_room_for_the_pipe_frame() {
        let mut component = initialized_component();
        // Quotes double when escaped: within the raw limit, over the frame budget.
        let id =
            component.begin_execute_script_inner("\"".repeat(super::MAX_SCRIPT_PAYLOAD / 2 + 1));
        assert_eq!(snapshot_code(&component, &id), "invalid_script");
        let id = component.begin_execute_script_inner("x".repeat(super::MAX_SCRIPT_PAYLOAD + 1));
        assert_eq!(snapshot_code(&component, &id), "invalid_script");
        let id = component.begin_execute_script_inner("x".repeat(1024));
        assert_ne!(snapshot_code(&component, &id), "invalid_script");

        let id =
            component.begin_show_test_notification_inner("title".into(), "x".repeat(64 * 1024));
        assert_eq!(snapshot_code(&component, &id), "invalid_json");
        let id = component.begin_show_test_notification_inner("title".into(), "text".into());
        assert_ne!(snapshot_code(&component, &id), "invalid_json");

        let id = component.begin_post_message_inner(format!(
            r#"{{"text":"{}"}}"#,
            "x".repeat(super::MAX_JSON_PAYLOAD)
        ));
        assert_eq!(snapshot_code(&component, &id), "invalid_json");
    }

    #[test]
    fn open_chat_bounds_account_and_chat_id_length() {
        // No Init: the worker has no configuration and never starts the UI.
        let mut component = EasyBusyChatAddIn::default();
        component.initialized = true;
        let mut open = |account: String, chat: String| {
            let id = component.begin_open_chat_inner(account, "Telegram".into(), chat);
            component.shared.operations.snapshot(&id).unwrap().code
        };
        assert_eq!(
            open("a".repeat(101), "chat".into()),
            "invalid_chat_selection"
        );
        assert_eq!(
            open("account".into(), "c".repeat(257)),
            "invalid_chat_selection"
        );
        assert_ne!(
            open("Я".repeat(100), "c".repeat(256)),
            "invalid_chat_selection"
        );
    }

    #[test]
    fn set_access_token_before_open_is_stored() {
        let mut component = initialized_component();
        assert!(component
            .set_access_token_inner("rotated-secret".into())
            .unwrap());
        let id = component.last_operation_id.clone();
        let snapshot = wait_terminal(&component, &id);
        assert_eq!(snapshot.code, "access_token_stored");
        assert_eq!(snapshot.action, "setAccessToken");
        let status = component.shared.operations.status_json(&id);
        assert!(!status.contains("rotated-secret"));
        assert!(!component.error_value().contains("rotated-secret"));
    }

    #[test]
    fn webhook_methods_require_init() {
        let mut component = EasyBusyChatAddIn::default();
        assert!(!component.get_webhook_inner(String::new()).unwrap());
        assert_eq!(
            snapshot_code(&component, &component.last_operation_id.clone()),
            "not_initialized"
        );
        assert!(!component
            .set_webhook_inner(String::new(), "https://example.com".into(), String::new())
            .unwrap());
        assert_eq!(
            snapshot_code(&component, &component.last_operation_id.clone()),
            "not_initialized"
        );
        assert!(!component.delete_webhook_inner("acc".into()).unwrap());
        assert_eq!(
            snapshot_code(&component, &component.last_operation_id.clone()),
            "not_initialized"
        );
    }

    #[test]
    fn webhook_validation_errors_are_local_and_never_echo_secrets() {
        let mut component = initialized_component();
        let cases = [
            (
                component.begin_set_webhook_inner(
                    "acc/1".into(),
                    "https://example.com".into(),
                    String::new(),
                ),
                "invalid_account_id",
                "setWebhook",
            ),
            (
                component.begin_set_webhook_inner(
                    String::new(),
                    "http://secret-host.example/path".into(),
                    String::new(),
                ),
                "invalid_webhook_url",
                "setWebhook",
            ),
            (
                component.begin_set_webhook_inner(
                    String::new(),
                    "https://example.com".into(),
                    "secret-token\n".into(),
                ),
                "invalid_webhook_token",
                "setWebhook",
            ),
            (
                component.begin_get_webhook_inner("bad id".into()),
                "invalid_account_id",
                "getWebhook",
            ),
            (
                component.begin_delete_webhook_inner("bad id".into()),
                "invalid_account_id",
                "deleteWebhook",
            ),
        ];
        for (id, code, action) in cases {
            let snapshot = component.shared.operations.snapshot(&id).unwrap();
            assert_eq!(snapshot.code, code);
            assert_eq!(snapshot.action, action);
            assert_eq!(snapshot.state, crate::operations::OperationState::Failed);
            let status = component.shared.operations.status_json(&id);
            assert!(!status.contains("secret"), "{status}");
        }
        assert!(!component.error_value().contains("secret"));
        assert!(!component.last_error.contains("secret"));
    }

    #[test]
    fn unread_counts_and_draft_methods_require_init() {
        let mut component = EasyBusyChatAddIn::default();
        assert!(!component.get_unread_counts_inner().unwrap());
        let id = component.last_operation_id.clone();
        assert_eq!(snapshot_code(&component, &id), "not_initialized");
        assert_eq!(
            component.shared.operations.snapshot(&id).unwrap().action,
            "getUnreadCounts"
        );
        assert!(!component
            .set_draft_inner("Telegram".into(), "acc".into(), "1".into(), "x".into())
            .unwrap());
        let id = component.last_operation_id.clone();
        assert_eq!(snapshot_code(&component, &id), "not_initialized");
        assert_eq!(
            component.shared.operations.snapshot(&id).unwrap().action,
            "setDraft"
        );
    }

    #[test]
    fn draft_validation_errors_are_local_and_never_echo_the_text() {
        let mut component = initialized_component();
        let draft = |component: &mut EasyBusyChatAddIn,
                     provider: &str,
                     account: &str,
                     chat: &str,
                     text: String| {
            component.begin_set_draft_inner(provider.into(), account.into(), chat.into(), text)
        };
        let cases = [
            (
                draft(&mut component, "viber", "acc", "1", "secret draft".into()),
                "invalid_provider",
            ),
            (
                draft(
                    &mut component,
                    "Telegram",
                    "acc/1",
                    "1",
                    "secret draft".into(),
                ),
                "invalid_account_id",
            ),
            (
                draft(
                    &mut component,
                    "Telegram",
                    "acc",
                    "chat-x",
                    "secret draft".into(),
                ),
                "invalid_chat_selection",
            ),
            (
                draft(
                    &mut component,
                    "Telegram",
                    "acc",
                    "1",
                    "secret\u{0}draft".into(),
                ),
                "invalid_draft_text",
            ),
            (
                draft(&mut component, "Telegram", "acc", "1", "secret".repeat(700)),
                "invalid_draft_text",
            ),
        ];
        for (id, code) in cases {
            let snapshot = component.shared.operations.snapshot(&id).unwrap();
            assert_eq!(snapshot.code, code);
            assert_eq!(snapshot.action, "setDraft");
            assert_eq!(snapshot.state, crate::operations::OperationState::Failed);
            let status = component.shared.operations.status_json(&id);
            assert!(!status.contains("secret"), "{status}");
        }
        assert!(!component.error_value().contains("secret"));
    }

    #[test]
    fn valid_draft_and_unread_requests_are_queued() {
        let mut component = initialized_component();
        assert!(component
            .set_draft_inner("3".into(), "acc".into(), "42".into(), String::new())
            .unwrap());
        assert!(component.get_unread_counts_inner().unwrap());
    }

    #[test]
    fn chat_operations_and_refresh_methods_require_init() {
        let mut component = EasyBusyChatAddIn::default();
        let checks: Vec<(bool, &str)> = vec![
            (
                component
                    .get_chat_metadata_inner("Telegram".into(), "a".into(), "1".into())
                    .unwrap(),
                "getChatMetadata",
            ),
            (
                component
                    .set_chat_metadata_inner(
                        "Telegram".into(),
                        "a".into(),
                        "1".into(),
                        r#"{"k":"v"}"#.into(),
                    )
                    .unwrap(),
                "setChatMetadata",
            ),
            (
                component
                    .assign_chat_inner(
                        "Telegram".into(),
                        "a".into(),
                        "1".into(),
                        "3f2504e0-4f89-11d3-9a0c-0305e82c3301".into(),
                    )
                    .unwrap(),
                "assignChat",
            ),
            (
                component
                    .unassign_chat_inner(
                        "Telegram".into(),
                        "a".into(),
                        "1".into(),
                        "3f2504e0-4f89-11d3-9a0c-0305e82c3301".into(),
                    )
                    .unwrap(),
                "unassignChat",
            ),
            (
                component
                    .get_chat_assignment_inner("Telegram".into(), "a".into(), "1".into())
                    .unwrap(),
                "getChatAssignment",
            ),
            (
                component
                    .add_chat_tag_inner(
                        "Telegram".into(),
                        "a".into(),
                        "1".into(),
                        "vip".into(),
                        String::new(),
                    )
                    .unwrap(),
                "addChatTag",
            ),
            (
                component
                    .remove_chat_tag_inner("Telegram".into(), "a".into(), "1".into(), "vip".into())
                    .unwrap(),
                "removeChatTag",
            ),
            (component.get_tags_inner(String::new()).unwrap(), "getTags"),
            (
                component.get_company_users_inner(String::new()).unwrap(),
                "getCompanyUsers",
            ),
            (
                component
                    .mark_chat_read_inner("Telegram".into(), "a".into(), "1".into())
                    .unwrap(),
                "markChatRead",
            ),
            (
                component
                    .set_refresh_token_inner("client".into(), "refresh".into())
                    .unwrap(),
                "setRefreshToken",
            ),
            (
                component.refresh_access_token_inner().unwrap(),
                "refreshAccessToken",
            ),
        ];
        let ids: Vec<String> = Vec::new();
        drop(ids);
        for (queued, _) in &checks {
            assert!(!queued);
        }
        // Each call left its own failed operation; check the last one and the action names.
        let id = component.last_operation_id.clone();
        assert_eq!(snapshot_code(&component, &id), "not_initialized");
        assert_eq!(
            component.shared.operations.snapshot(&id).unwrap().action,
            "refreshAccessToken"
        );
    }

    #[test]
    fn chat_operation_validation_errors_are_local_and_never_echo_values() {
        let mut component = initialized_component();
        let cases = [
            (
                component.begin_get_chat_metadata_inner("viber".into(), "a".into(), "1".into()),
                "invalid_provider",
                "getChatMetadata",
            ),
            (
                component.begin_mark_chat_read_inner("TikTok".into(), "a/b".into(), "1".into()),
                "invalid_account_id",
                "markChatRead",
            ),
            (
                component.begin_get_chat_assignment_inner("12".into(), "a".into(), "x".into()),
                "invalid_chat_selection",
                "getChatAssignment",
            ),
            (
                component.begin_set_chat_metadata_inner(
                    "Telegram".into(),
                    "a".into(),
                    "1".into(),
                    r#"{"k":{"secret":1}}"#.into(),
                ),
                "invalid_chat_metadata",
                "setChatMetadata",
            ),
            (
                component.begin_assign_chat_inner(
                    "Telegram".into(),
                    "a".into(),
                    "1".into(),
                    "secret-user".into(),
                ),
                "invalid_user_ids",
                "assignChat",
            ),
            (
                component.begin_unassign_chat_inner(
                    "Telegram".into(),
                    "a".into(),
                    "1".into(),
                    "[]".into(),
                ),
                "invalid_user_ids",
                "unassignChat",
            ),
            (
                component.begin_add_chat_tag_inner(
                    "Telegram".into(),
                    "a".into(),
                    "1".into(),
                    "system_secret".into(),
                    String::new(),
                ),
                "invalid_chat_tag",
                "addChatTag",
            ),
            (
                component.begin_add_chat_tag_inner(
                    "Telegram".into(),
                    "a".into(),
                    "1".into(),
                    "vip".into(),
                    "secret".into(),
                ),
                "invalid_chat_tag",
                "addChatTag",
            ),
            (
                component.begin_remove_chat_tag_inner(
                    "Telegram".into(),
                    "a".into(),
                    "1".into(),
                    "".into(),
                ),
                "invalid_chat_tag",
                "removeChatTag",
            ),
            (
                component.begin_get_tags_inner("secret".repeat(20)),
                "invalid_query",
                "getTags",
            ),
            (
                component.begin_get_company_users_inner("secret\u{1}".into()),
                "invalid_query",
                "getCompanyUsers",
            ),
        ];
        for (id, code, action) in cases {
            let snapshot = component.shared.operations.snapshot(&id).unwrap();
            assert_eq!(snapshot.code, code, "{action}");
            assert_eq!(snapshot.action, action);
            assert_eq!(snapshot.state, crate::operations::OperationState::Failed);
            assert!(!component
                .shared
                .operations
                .status_json(&id)
                .contains("secret"));
        }
        assert!(!component.error_value().contains("secret"));
    }

    #[test]
    fn valid_chat_operations_are_queued_with_their_action_names() {
        let mut component = initialized_component();
        assert!(component
            .get_chat_metadata_inner("TikTok".into(), "acc".into(), "42".into())
            .unwrap());
        assert_eq!(
            component
                .shared
                .operations
                .snapshot(&component.last_operation_id.clone())
                .unwrap()
                .action,
            "getChatMetadata"
        );
        assert!(component
            .set_chat_metadata_inner(
                "12".into(),
                "acc".into(),
                "42".into(),
                r#"{"1c.ref":"x","old":null}"#.into()
            )
            .unwrap());
        assert!(component
            .add_chat_tag_inner(
                "Telegram".into(),
                "acc".into(),
                "42".into(),
                "VIP".into(),
                "#fff".into()
            )
            .unwrap());
        assert!(component.get_tags_inner(String::new()).unwrap());
        assert!(component.get_company_users_inner("ivan".into()).unwrap());
    }

    #[test]
    fn set_refresh_token_is_sync_in_memory_and_init_clears_it() {
        let mut component = initialized_component();
        assert!(!component
            .set_refresh_token_inner("bad client".into(), "refresh-secret".into())
            .unwrap());
        let id = component.last_operation_id.clone();
        assert_eq!(snapshot_code(&component, &id), "invalid_refresh_token");
        assert!(!component
            .shared
            .operations
            .status_json(&id)
            .contains("refresh-secret"));
        assert!(component.shared.refresh_credentials.read().is_none());

        assert!(component
            .set_refresh_token_inner("onec".into(), "refresh-secret".into())
            .unwrap());
        assert!(component.shared.refresh_credentials.read().is_some());
        let id = component.last_operation_id.clone();
        let snapshot = wait_terminal(&component, &id);
        assert_eq!(snapshot.code, "refresh_token_set");
        assert_eq!(snapshot.action, "setRefreshToken");
        assert!(!component
            .shared
            .operations
            .status_json(&id)
            .contains("refresh-secret"));

        assert!(component
            .set_refresh_token_inner(String::new(), String::new())
            .unwrap());
        assert!(component.shared.refresh_credentials.read().is_none());
        let id = component.last_operation_id.clone();
        assert_eq!(wait_terminal(&component, &id).code, "refresh_token_cleared");

        assert!(component
            .set_refresh_token_inner("onec".into(), "refresh-secret".into())
            .unwrap());
        assert!(component
            .init_component_inner(
                "https://api.easy-busy.cloud".into(),
                "company".into(),
                "synthetic".into()
            )
            .unwrap());
        assert!(component.shared.refresh_credentials.read().is_none());
    }

    #[test]
    fn refresh_access_token_without_refresh_token_fails_with_auth_error() {
        let mut component = initialized_component();
        while component.shared.events.pop().is_some() {}
        assert!(!component.refresh_access_token_inner().unwrap());
        let id = component.last_operation_id.clone();
        assert_eq!(snapshot_code(&component, &id), "refresh_token_not_set");
        let mut saw_auth_error = false;
        while let Some(event) = component.shared.events.pop() {
            if event.contains("\"auth_error\"") {
                assert!(event.contains("refresh_token_not_set"));
                saw_auth_error = true;
            }
        }
        assert!(saw_auth_error);
    }

    #[test]
    fn signal_open_and_draft_accept_name_and_id() {
        let mut component = initialized_component();
        for provider in ["Signal", "signal", "13"] {
            assert!(component
                .open_chat_inner("acc".into(), provider.into(), "42".into())
                .unwrap());
            assert!(component
                .set_draft_inner(provider.into(), "acc".into(), "42".into(), "x".into())
                .unwrap());
        }
    }

    #[test]
    fn tiktok_is_provider_twelve() {
        assert_eq!(super::canonical_provider("12"), Some("TikTok"));
        assert_eq!(super::canonical_provider("tiktok"), Some("TikTok"));
        assert_eq!(super::canonical_provider("13"), Some("Signal"));
        assert_eq!(super::canonical_provider(" signal "), Some("Signal"));
        assert_eq!(super::canonical_provider("14"), None);
        let mut component = initialized_component();
        assert!(component
            .ensure_contact_inner(
                "TikTok".into(),
                "acc".into(),
                "@some.user_1".into(),
                String::new()
            )
            .unwrap());
        assert!(component
            .set_draft_inner("12".into(), "acc".into(), "42".into(), "x".into())
            .unwrap());
    }

    #[test]
    fn instances_have_distinct_pipe_identity_and_live_properties() {
        let first = EasyBusyChatAddIn::default();
        let second = EasyBusyChatAddIn::default();
        assert_ne!(first.instance_id, second.instance_id);
        first
            .shared
            .connected
            .store(true, std::sync::atomic::Ordering::Release);
        first.shared.set_public_error("background failure");
        assert!(first.connected_value());
        assert_eq!(first.error_value(), "background failure");
    }

    #[test]
    fn done_joins_worker_and_prevents_further_commands() {
        use native_api_1c::native_api_1c_core::interface::AddInWrapper;
        let mut component = EasyBusyChatAddIn::default();
        component.done();
        assert!(component.worker.is_none());
        assert!(!component.initialized);
        assert!(!component.open_inner().unwrap());
        component.done();
    }

    fn initialized_component() -> EasyBusyChatAddIn {
        let mut component = EasyBusyChatAddIn::default();
        assert!(component
            .init_component_inner(
                "https://api.easy-busy.cloud".into(),
                "company".into(),
                "synthetic".into()
            )
            .unwrap());
        component
    }

    fn wait_terminal(
        component: &EasyBusyChatAddIn,
        id: &str,
    ) -> crate::operations::OperationSnapshot {
        let started = std::time::Instant::now();
        loop {
            let snapshot = component.shared.operations.snapshot(id).unwrap();
            if snapshot.state.is_terminal() {
                return snapshot;
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn web_plugin_settings_require_init() {
        let mut component = EasyBusyChatAddIn::default();
        assert!(!component
            .set_web_plugin_settings_inner(r#"{"lang":"ru-RU"}"#.into())
            .unwrap());
        let snapshot = component
            .shared
            .operations
            .snapshot(&component.last_operation_id)
            .unwrap();
        assert_eq!(snapshot.code, "not_initialized");
    }

    #[test]
    fn web_plugin_settings_partial_update_merges_and_completes_as_stored_before_open() {
        let mut component = initialized_component();
        assert!(component
            .set_web_plugin_settings_inner(
                r##"{"lang":"kk-KZ","muted":false,"theme":{"colors":{"primary":"#2563EB","background":"#FFFFFF"},"logoUrl":"https://example.com/logo.png","websiteUrl":"https://example.com","fontFamily":"Arial"}}"##.into()
            )
            .unwrap());
        assert!(component
            .set_web_plugin_settings_inner(r##"{"theme":{"colors":{"primary":"#000000"}}}"##.into())
            .unwrap());
        let id = component.last_operation_id.clone();
        let snapshot = wait_terminal(&component, &id);
        assert_eq!(snapshot.code, "web_plugin_settings_stored");
        let result = snapshot.result.unwrap();
        assert_eq!(result["lang"], "kk-KZ");
        assert_eq!(result["effectiveLang"], "ru-RU");
        assert_eq!(result["rendered"], false);
        assert_eq!(result["appliedOnFirstRender"], true);
        let settings = component.shared.web_plugin_settings.read().clone();
        assert_eq!(settings.lang, "kk-KZ");
        assert_eq!(settings.theme.colors["primary"], "#000000");
        assert_eq!(settings.theme.colors["background"], "#FFFFFF");
        assert_eq!(settings.theme.font_family.as_deref(), Some("Arial"));
        assert!(component.last_error.is_empty());
    }

    #[test]
    fn invalid_web_plugin_settings_leave_state_unchanged_and_set_last_error() {
        let mut component = initialized_component();
        assert!(component
            .set_web_plugin_settings_inner(r#"{"lang":"en-US","muted":true}"#.into())
            .unwrap());
        // Its completion clears LastError; wait so it cannot race the rejections below.
        let id = component.last_operation_id.clone();
        wait_terminal(&component, &id);
        let before = component.shared.web_plugin_settings.read().clone();
        for json in [
            "{broken",
            "null",
            r#"{"lang":"ru-RU","theme":{"colors":{"primary":null}}}"#,
            r#"{"lang":"ru-RU","accessToken":"x"}"#,
            r#"{"muted":1}"#,
        ] {
            assert!(
                !component
                    .set_web_plugin_settings_inner(json.into())
                    .unwrap(),
                "{json}"
            );
            let snapshot = component
                .shared
                .operations
                .snapshot(&component.last_operation_id)
                .unwrap();
            assert_eq!(snapshot.code, "invalid_web_plugin_settings");
            assert_eq!(snapshot.state, crate::operations::OperationState::Failed);
            assert!(!component.error_value().is_empty());
            assert_eq!(
                *component.shared.web_plugin_settings.read(),
                before,
                "{json}"
            );
        }
    }

    #[test]
    fn empty_settings_object_succeeds_without_changes() {
        let mut component = initialized_component();
        let before = component.shared.web_plugin_settings.read().clone();
        assert!(component
            .set_web_plugin_settings_inner("{}".into())
            .unwrap());
        assert_eq!(*component.shared.web_plugin_settings.read(), before);
    }

    #[test]
    fn mute_notifications_and_settings_share_one_state_across_reinit() {
        let mut component = initialized_component();
        component.mute_notifications_inner(true);
        assert!(component.shared.web_plugin_settings.read().muted);
        assert!(component
            .set_web_plugin_settings_inner(r#"{"lang":"es-ES"}"#.into())
            .unwrap());
        assert!(
            component.shared.web_plugin_settings.read().muted,
            "lang-only call keeps mute"
        );
        assert!(component
            .set_web_plugin_settings_inner(r#"{"muted":false}"#.into())
            .unwrap());
        component.mute_notifications_inner(true);
        // Close and a repeated Init must not reset the instance settings.
        component.close_inner();
        assert!(component
            .init_component_inner(
                "https://api.easy-busy.cloud".into(),
                "company-2".into(),
                "synthetic".into()
            )
            .unwrap());
        let id = component.last_operation_id.clone();
        wait_terminal(&component, &id);
        let settings = component.shared.web_plugin_settings.read().clone();
        assert!(settings.muted);
        assert_eq!(settings.lang, "es-ES");
    }

    #[test]
    fn rejected_enqueue_does_not_commit_settings() {
        use native_api_1c::native_api_1c_core::interface::AddInWrapper;
        let mut component = initialized_component();
        component.done();
        // Done stops the worker; the call must fail without touching the stored settings.
        component.initialized = true;
        assert!(!component
            .set_web_plugin_settings_inner(r#"{"lang":"ru-RU"}"#.into())
            .unwrap());
        assert_eq!(component.shared.web_plugin_settings.read().lang, "uk-UA");
    }

    #[test]
    fn unsupported_api_url_is_rejected_before_configure() {
        let mut component = EasyBusyChatAddIn::default();
        assert!(!component
            .init_component_inner(
                "https://example.invalid".into(),
                "company".into(),
                "synthetic".into()
            )
            .unwrap());
        assert_eq!(
            component
                .shared
                .operations
                .snapshot(&component.last_operation_id)
                .unwrap()
                .code,
            "invalid_api_base_url"
        );
    }
}
