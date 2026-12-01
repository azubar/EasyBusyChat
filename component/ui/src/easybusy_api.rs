use crate::ChatConfig;
use serde_json::{json, Value};

mod chat_ops;
mod refresh;
mod winhttp;
pub use chat_ops::ChatOpPayload;
pub(crate) use chat_ops::CHAT_OPS;
pub(crate) use refresh::{RefreshCredentials, RefreshedTokens};
use winhttp::ParsedBaseUrl;
pub(crate) use winhttp::WinHttpTransport;

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const CHAT_TYPE_USER: i64 = 0;
const PAGE_SIZE: usize = 100;
const MAX_LOOKUP_PAGES: usize = 100;

pub struct OperationControl {
    cancelled: std::sync::atomic::AtomicBool,
    deadline: std::time::Instant,
    /// The WinHTTP request handle in flight (as `usize`, so the control stays Send + Sync).
    /// `cancel` takes and closes it, which aborts a blocked WinHTTP call.
    active_request: std::sync::Mutex<Option<usize>>,
}
impl OperationControl {
    pub fn new(timeout: std::time::Duration) -> Self {
        Self {
            cancelled: std::sync::atomic::AtomicBool::new(false),
            deadline: std::time::Instant::now() + timeout,
            active_request: std::sync::Mutex::new(None),
        }
    }
    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        let active = self.active_request().take();
        if let Some(handle) = active {
            winhttp::close_handle(handle);
        }
    }
    pub(crate) fn deadline(&self) -> std::time::Instant {
        self.deadline
    }
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }
    fn active_request(&self) -> std::sync::MutexGuard<'_, Option<usize>> {
        self.active_request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Registers the request handle for `cancel`. `Ok(false)`: another request of this
    /// operation is registered, so this one is not (the caller keeps and closes it).
    /// `Err(api_cancelled)`: already cancelled, the caller closes the handle.
    fn attach_request(&self, handle: usize) -> Result<bool, ApiFailure> {
        let mut active = self.active_request();
        // `cancel` sets the flag before it locks, so a handle stored here is always seen by it.
        if self.is_cancelled() {
            return Err(validation_failure("api_cancelled", "Operation cancelled"));
        }
        if active.is_some() {
            return Ok(false);
        }
        *active = Some(handle);
        Ok(true)
    }
    /// Takes the registered handle back; `None` when `cancel` already closed it.
    fn detach_request(&self) -> Option<usize> {
        self.active_request().take()
    }
    pub(crate) fn checkpoint(&self) -> Result<(), ApiFailure> {
        if self.is_cancelled() {
            return Err(validation_failure("api_cancelled", "Operation cancelled"));
        }
        if std::time::Instant::now() >= self.deadline {
            return Err(validation_failure(
                "api_timeout",
                "API operation deadline exceeded",
            ));
        }
        Ok(())
    }
    fn remaining_ms(&self) -> Result<i32, ApiFailure> {
        self.checkpoint()?;
        Ok(self
            .deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32)
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveIdentityPayload {
    pub provider: String,
    pub account_id: String,
    pub identity: IdentityPayload,
    #[serde(default)]
    pub contact_name: String,
    #[serde(default)]
    pub chat_type: i64,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct IdentityPayload {
    #[serde(rename = "type")]
    pub identity_type: String,
    pub value: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ApiFailure {
    pub code: &'static str,
    pub message: String,
    pub partial_result: Option<Value>,
}

#[derive(Clone, Debug)]
pub(crate) struct ApiResponse {
    status: u32,
    body: Value,
}

pub(crate) trait ApiTransport {
    fn checkpoint(&self) -> Result<(), ApiFailure> {
        Ok(())
    }
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<ApiResponse, ApiFailure>;
    /// A request without the Authorization header (the token refresh endpoint).
    fn request_anonymous(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<ApiResponse, ApiFailure> {
        self.request(method, path, body)
    }
}

pub(crate) struct EasyBusyApiClient<T = WinHttpTransport> {
    config: ChatConfig,
    transport: T,
}

impl EasyBusyApiClient<WinHttpTransport> {
    pub(crate) fn new_with_control(
        config: ChatConfig,
        control: std::sync::Arc<OperationControl>,
    ) -> Result<Self, ApiFailure> {
        let transport = WinHttpTransport {
            base: ParsedBaseUrl::parse(&config.api_base_url)?,
            access_token: config.access_token.clone(),
            control,
        };
        Ok(Self { config, transport })
    }
}

impl<T: ApiTransport> EasyBusyApiClient<T> {
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<ApiResponse, ApiFailure> {
        self.transport.checkpoint()?;
        let mut response = self.transport.request(method, path, body)?;
        if !(200..300).contains(&response.status) {
            response.body = sanitize_error(&response.body, &self.config.access_token, 0);
        }
        Ok(response)
    }

    /// For endpoints whose success response is a JSON document: an empty HTTP 200 is how the
    /// production API answers an invalid access token, so it is reported as `api_unauthorized`.
    fn request_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<ApiResponse, ApiFailure> {
        let response = self.request(method, path, body)?;
        require_json_body(&response)?;
        Ok(response)
    }

    pub(crate) fn ensure_contact(
        &self,
        payload: &ResolveIdentityPayload,
    ) -> Result<Value, ApiFailure> {
        validate_payload(payload)?;
        let resolution = self.resolve_contact(payload)?;
        Ok(json!({
            "provider": payload.provider,
            "accountId": payload.account_id,
            "identityType": payload.identity.identity_type,
            "contact": resolution.contact,
            "contactCreated": resolution.created,
            "contactUpdated": false,
        }))
    }

    pub(crate) fn resolve_chat(
        &self,
        payload: &ResolveIdentityPayload,
    ) -> Result<Value, ApiFailure> {
        validate_payload(payload)?;
        if payload.chat_type != CHAT_TYPE_USER {
            return Err(ApiFailure {
                code: "invalid_chat_type",
                message: "Only user chatType=0 is supported for phone/username identity"
                    .to_string(),
                partial_result: None,
            });
        }

        if phone_chat_supported(payload) {
            return self.resolve_phone_chat(payload);
        }
        let contact_resolution = self.resolve_contact(payload)?;
        let chat_resolution = self
            .resolve_or_create_chat(payload, &contact_resolution.contact)
            .map_err(|mut error| {
                let mut partial = error
                    .partial_result
                    .take()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                partial["contact"] = contact_resolution.contact.clone();
                partial["contactCreated"] = json!(contact_resolution.created);
                partial["opened"] = json!(false);
                error.partial_result = Some(partial);
                error
            })?;

        Ok(json!({
            "provider": payload.provider,
            "accountId": payload.account_id,
            "identityType": payload.identity.identity_type,
            "contact": contact_resolution.contact,
            "chat": chat_resolution.chat,
            "contactCreated": contact_resolution.created,
            "contactUpdated": false,
            "chatCreated": chat_resolution.created,
            "opened": false,
        }))
    }

    fn resolve_phone_chat(&self, payload: &ResolveIdentityPayload) -> Result<Value, ApiFailure> {
        // Company contacts are optional for Telegram: the account's chat endpoint resolves the phone.
        // ViberPersonal answers a phone-only POST /chat with 404 "Contact not found", so a missing
        // contact is created first exactly like the web app does (POST /contact with id="").
        let before = self.find_contact(payload)?;
        let mut contact = before.clone().unwrap_or(Value::Null);
        let mut contact_created = false;
        let with_partial = |contact: &Value, created: bool| {
            let contact = contact.clone();
            move |mut error: ApiFailure| {
                let mut partial = error
                    .partial_result
                    .take()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                partial["contact"] = contact.clone();
                partial["contactCreated"] = json!(created);
                partial["opened"] = json!(false);
                error.partial_result = Some(partial);
                error
            }
        };
        let existing = self
            .find_chat(payload, &contact)
            .map_err(with_partial(&contact, false))?;
        let chat = match existing {
            Some(chat) => ChatResolution {
                chat,
                created: false,
            },
            None => {
                if contact_required_before_chat(payload, &contact) {
                    let created = self
                        .create_contact(payload)
                        .map_err(with_partial(&Value::Null, false))?;
                    contact = created.contact;
                    contact_created = created.created;
                }
                self.create_chat_reconciled(payload, &contact)
                    .map_err(with_partial(&contact, contact_created))?
            }
        };
        let mut result = json!({
            "provider": payload.provider, "accountId": payload.account_id,
            "identityType": payload.identity.identity_type,
            "contact": contact, "chat": chat.chat,
            "contactCreated": contact_created, "contactUpdated": false,
            "chatCreated": chat.created, "opened": false,
        });
        if contact_created {
            result["contactCreationSource"] = json!("contact_before_chat");
        }
        if before.is_none() && result["contact"].is_null() {
            // POST succeeded. A metadata read must never hide that fact or cause another POST.
            match self.find_contact(payload) {
                Ok(Some(contact)) => {
                    result["contact"] = contact;
                    result["contactCreated"] = json!(chat.created);
                    if chat.created {
                        result["contactCreationSource"] = json!("chat");
                    }
                }
                Ok(None) => match self.register_chat_contact(payload, &chat.chat) {
                    Ok(resolution) => {
                        result["contact"] = resolution.contact;
                        result["contactCreated"] = json!(resolution.created);
                        result["contactCreationSource"] = json!("contact_after_chat");
                    }
                    Err(error) => {
                        result["contactResolved"] = json!(false);
                        result["contactLookupWarning"] = json!({"code":error.code,"message":error.message,"details":error.partial_result});
                    }
                },
                Err(error) => {
                    result["contactResolved"] = json!(false);
                    result["contactLookupWarning"] = json!({"code":error.code,"message":error.message,"details":error.partial_result});
                }
            }
        }
        if result.get("contactResolved").is_none() {
            result["contactResolved"] = json!(!result["contact"].is_null());
        }
        Ok(result)
    }

    fn register_chat_contact(
        &self,
        payload: &ResolveIdentityPayload,
        chat: &Value,
    ) -> Result<ContactResolution, ApiFailure> {
        let chat_id = require_response_id(chat, "Chat")?;
        chat_id.parse::<i64>().map_err(|_| {
            validation_failure(
                "api_invalid_response",
                "Chat ID is not int64; contact registration was not attempted",
            )
        })?;
        let path = format!(
            "/chats/v1/{}/{}/account/{}/chat/{}/members",
            percent_encode(&payload.provider),
            percent_encode(&self.config.company_id),
            percent_encode(&payload.account_id),
            percent_encode(&chat_id)
        );
        let response = self.request_json("GET", &path, None)?;
        ensure_success(&response)?;
        let mut members = extract_items(&response.body)?
            .into_iter()
            .filter(|member| {
                member.get("notExists").and_then(Value::as_bool) != Some(true)
                    && member
                        .get("provider")
                        .and_then(Value::as_str)
                        .is_none_or(|p| p.eq_ignore_ascii_case(&payload.provider))
                    && member
                        .get("accountId")
                        .and_then(Value::as_str)
                        .is_none_or(|a| a == payload.account_id)
                    && member.get("type").is_none_or(is_user_chat_type)
            })
            .collect::<Vec<_>>();
        deduplicate_by_id(&mut members);
        let chat_username = telegram_username(chat);
        let mut matched = members
            .iter()
            .filter(|member| {
                contact_matches(member, payload)
                    || chat_username.is_some_and(|expected| {
                        telegram_username(member).is_some_and(|name| username_eq(name, expected))
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        // A User chat with exactly one returned member identifies its recipient without guessing IDs.
        let member = if matched.len() == 1 {
            matched.remove(0)
        } else if matched.is_empty() && members.len() == 1 {
            members.remove(0)
        } else {
            return Err(validation_failure("contact_id_unresolved", "Chat was resolved, but its recipient contact could not be identified unambiguously"));
        };
        let member_id = require_response_id(&member, "Chat member contact")?;
        self.post_contact(
            &with_default_contact_name(payload),
            member_id,
            telegram_username(&member),
        )
    }

    fn collect_pages(
        &self,
        base: &str,
        offset_key: &str,
        take_key: &str,
    ) -> Result<Vec<Value>, ApiFailure> {
        let mut items = Vec::new();
        let mut previous_first_id = None;
        for page in 0..MAX_LOOKUP_PAGES {
            let separator = if base.ends_with('?') { "" } else { "&" };
            let path = format!(
                "{base}{separator}{offset_key}={}&{take_key}={PAGE_SIZE}",
                page * PAGE_SIZE
            );
            let response = self.request_json("GET", &path, None)?;
            ensure_success(&response)?;
            let batch = extract_items(&response.body)?;
            let complete = batch.len() < PAGE_SIZE;
            // A server that ignores the offset returns the first page forever; never treat that
            // as a complete lookup and never spend the whole deadline on identical pages.
            let first_id = batch
                .first()
                .and_then(|item| value_as_string(item.get("id")));
            if page > 0 && first_id.is_some() && first_id == previous_first_id {
                return Err(validation_failure(
                    "api_lookup_incomplete",
                    "Lookup paging returned the same page twice; creation is blocked",
                ));
            }
            previous_first_id = first_id;
            items.extend(batch);
            if complete {
                return Ok(items);
            }
        }
        Err(validation_failure(
            "api_lookup_incomplete",
            "Lookup page limit reached; creation is blocked until existing items can be ruled out",
        ))
    }

    fn resolve_contact(
        &self,
        payload: &ResolveIdentityPayload,
    ) -> Result<ContactResolution, ApiFailure> {
        match self.find_contact(payload)? {
            Some(contact) => {
                require_response_id(&contact, "Contact")?;
                Ok(ContactResolution {
                    contact,
                    created: false,
                })
            }
            None => self.create_contact(payload),
        }
    }

    fn find_contact(&self, payload: &ResolveIdentityPayload) -> Result<Option<Value>, ApiFailure> {
        // Scope is asserted by the server filter, not inferred from missing fields in an arbitrary company response.
        let base = format!(
            "/chats/v1/{}/contacts?provider={}&accountId={}",
            percent_encode(&self.config.company_id),
            percent_encode(&payload.provider),
            percent_encode(&payload.account_id)
        );
        let mut matches = self
            .collect_pages(&base, "skip", "take")?
            .into_iter()
            .filter(|contact| contact_matches(contact, payload))
            .collect::<Vec<_>>();
        deduplicate_by_id(&mut matches);
        match matches.len() {
            0 => Ok(None),
            1 => Ok(Some(matches.remove(0))),
            _ => Err(validation_failure(
                "contact_identity_conflict",
                "Multiple contacts match the same provider/account identity",
            )),
        }
    }

    fn provider_contact_id(&self, payload: &ResolveIdentityPayload) -> Result<String, ApiFailure> {
        // The ID comes exclusively from ContactModel returned by this selected provider/account.
        // Neither the phone nor a generated UUID is an identifier source.
        let base = format!(
            "/chats/v1/{}/{}/account/{}/contacts?query={}&isGlobal=true",
            percent_encode(&payload.provider),
            percent_encode(&self.config.company_id),
            percent_encode(&payload.account_id),
            percent_encode(&payload.identity.value)
        );
        let mut matches = self
            .collect_pages(&base, "skip", "take")?
            .into_iter()
            .filter(|contact| contact_matches(contact, payload))
            .collect::<Vec<_>>();
        deduplicate_by_id(&mut matches);
        match matches.len() {
            1 => require_response_id(&matches[0], "Provider contact"),
            0 => Err(validation_failure("contact_id_unresolved", "Не удалось получить идентификатор контакта у провайдера по телефону/username. API требует непустой ContactModel.id; контакт и чат не создавались. Контракт создания нового контакта требует подтверждения сервиса.")),
            _ => Err(validation_failure("contact_identity_conflict", "Provider lookup returned multiple contacts for the same identity")),
        }
    }

    fn create_contact(
        &self,
        payload: &ResolveIdentityPayload,
    ) -> Result<ContactResolution, ApiFailure> {
        let named = with_default_contact_name(payload);
        if payload.identity.identity_type == "phone" {
            // Web app contract (CreateContactModal): a new contact is posted with id="" and the
            // service assigns its ContactModel.id. The phone is never turned into an ID here.
            return self.post_contact(&named, String::new(), None);
        }
        let provider_id = self.provider_contact_id(payload)?;
        self.post_contact(&named, provider_id, None)
    }

    fn post_contact(
        &self,
        payload: &ResolveIdentityPayload,
        provider_id: String,
        provider_username: Option<&str>,
    ) -> Result<ContactResolution, ApiFailure> {
        let (first_name, last_name) = split_contact_name(&payload.contact_name);
        let mut contact = json!({
            "id": provider_id,
            "firstName": first_name,
            "lastName": last_name,
            "phoneNumber": null,
            "userName": null,
            "type": "User",
        });
        if payload.identity.identity_type == "phone" {
            contact["phoneNumber"] = Value::String(payload.identity.value.clone());
            if let Some(username) = provider_username {
                contact["userName"] = json!(username);
            }
        } else {
            contact["userName"] = Value::String(payload.identity.value.clone());
        }

        let path = format!(
            "/chats/v1/{}/{}/account/{}/contact",
            percent_encode(&payload.provider),
            percent_encode(&self.config.company_id),
            percent_encode(&payload.account_id),
        );
        let response = self.request_json("POST", &path, Some(&contact))?;
        if response.status == 409 {
            // Another caller created the same contact between lookup and POST.
            if let Some(existing) = self.find_contact(payload)? {
                require_response_id(&existing, "Contact")?;
                return Ok(ContactResolution {
                    contact: existing,
                    created: false,
                });
            }
        }
        ensure_success(&response)?;
        require_response_id(&response.body, "Created contact").map_err(|mut error| {
            error.partial_result = Some(uncertain_post_result());
            error
        })?;
        Ok(ContactResolution {
            contact: response.body,
            created: true,
        })
    }

    fn resolve_or_create_chat(
        &self,
        payload: &ResolveIdentityPayload,
        contact: &Value,
    ) -> Result<ChatResolution, ApiFailure> {
        match self.find_chat(payload, contact)? {
            Some(chat) => Ok(ChatResolution {
                chat,
                created: false,
            }),
            None => self.create_chat_reconciled(payload, contact),
        }
    }

    fn find_chat(
        &self,
        payload: &ResolveIdentityPayload,
        contact: &Value,
    ) -> Result<Option<Value>, ApiFailure> {
        if let Some(chat) = self.find_chat_by_contact_id(payload, contact) {
            return Ok(Some(chat));
        }
        // Query filters title/lastMessage, so it cannot prove absence of a phone/username chat.
        let base = format!(
            "/chats/v1/{}/{}/account/{}/chats?",
            percent_encode(&payload.provider),
            percent_encode(&self.config.company_id),
            percent_encode(&payload.account_id)
        );
        let mut chats = self
            .collect_pages(&base, "Offset", "Take")?
            .into_iter()
            .filter(|chat| chat_matches(chat, contact, payload))
            .collect::<Vec<_>>();
        deduplicate_by_id(&mut chats);

        match chats.len() {
            0 => Ok(None),
            1 => {
                let chat = chats.remove(0);
                require_response_id(&chat, "Chat")?;
                Ok(Some(chat))
            }
            _ => Err(ApiFailure {
                code: "api_conflict",
                message: "Multiple chats match the resolved contact".to_string(),
                partial_result: Some(json!({ "contact": contact })),
            }),
        }
    }

    /// Personal Viber/Telegram User chats share the ID of their contact, so a known contact
    /// is checked with one GET instead of paging through every chat of the account.
    /// Any failure here only falls back to the full lookup.
    fn find_chat_by_contact_id(
        &self,
        payload: &ResolveIdentityPayload,
        contact: &Value,
    ) -> Option<Value> {
        if !is_personal_phone_provider(&payload.provider) {
            return None;
        }
        let contact_id = value_as_string(contact.get("id"))?;
        let path = format!(
            "/chats/v1/{}/{}/account/{}/chat/{}",
            percent_encode(&payload.provider),
            percent_encode(&self.config.company_id),
            percent_encode(&payload.account_id),
            percent_encode(&contact_id)
        );
        let response = self.request_json("GET", &path, None).ok()?;
        if !(200..300).contains(&response.status) {
            return None;
        }
        let chat = response.body;
        (chat_matches(&chat, contact, payload) && require_response_id(&chat, "Chat").is_ok())
            .then_some(chat)
    }

    fn create_chat_reconciled(
        &self,
        payload: &ResolveIdentityPayload,
        contact: &Value,
    ) -> Result<ChatResolution, ApiFailure> {
        match self.create_chat(payload, contact) {
            Err(error) if error.code == "api_conflict" => {
                // A concurrent caller created the chat between lookup and POST.
                match self.find_chat(payload, contact)? {
                    Some(chat) => Ok(ChatResolution {
                        chat,
                        created: false,
                    }),
                    None => Err(error),
                }
            }
            result => result,
        }
    }

    fn create_chat(
        &self,
        payload: &ResolveIdentityPayload,
        contact: &Value,
    ) -> Result<ChatResolution, ApiFailure> {
        if phone_chat_supported(payload) {
            let mut body =
                json!({"chatType":"User","users":[{"phoneNumber":payload.identity.value}]});
            // Viber can require a known stored contact even though the generic DTO permits phone only.
            // Preserve an ID already returned by the selected account; do not resolve or invent one here.
            if payload.provider.eq_ignore_ascii_case("ViberPersonal") {
                if let Some(id) =
                    value_as_string(contact.get("id")).and_then(|id| id.parse::<i64>().ok())
                {
                    body["contactId"] = json!(id);
                    body["users"][0]["contactId"] = json!(id);
                }
            }
            return self.post_chat(payload, contact, &body);
        }
        let numeric_contact_id = require_response_id(contact, "Contact")?.parse::<i64>()
            .map_err(|_| validation_failure("api_contact_id_invalid", "ContactModel.id cannot be represented as CreateChatRequestModel.contactId (int64); chat creation was not attempted"))?;
        let mut user = json!({
            "contactId": numeric_contact_id,
            "phoneNumber": null,
            "userName": null,
        });
        if payload.identity.identity_type == "phone" {
            user["phoneNumber"] = Value::String(payload.identity.value.clone());
        } else {
            user["userName"] = Value::String(payload.identity.value.clone());
        }
        let body = json!({
            "contactId": numeric_contact_id,
            "chatType": "User",
            "users": [user],
            "title": null,
        });
        self.post_chat(payload, contact, &body)
    }

    fn post_chat(
        &self,
        payload: &ResolveIdentityPayload,
        contact: &Value,
        body: &Value,
    ) -> Result<ChatResolution, ApiFailure> {
        let path = format!(
            "/chats/v1/{}/{}/account/{}/chat",
            percent_encode(&payload.provider),
            percent_encode(&self.config.company_id),
            percent_encode(&payload.account_id),
        );
        let response = self.request_json("POST", &path, Some(body))?;
        ensure_success(&response).map_err(|mut error| {
            let mut partial = error.partial_result.take().unwrap_or_else(|| json!({}));
            partial["contact"] = contact.clone();
            error.partial_result = Some(partial);
            error
        })?;
        require_response_id(&response.body, "Created chat").map_err(|mut error| {
            let mut partial = uncertain_post_result();
            partial["contact"] = contact.clone();
            error.partial_result = Some(partial);
            error
        })?;
        Ok(ChatResolution {
            chat: response.body,
            created: true,
        })
    }
}

/// `webhook` IPC payload. Debug is hand-written so the URL and bearer token never reach a log.
#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookPayload {
    pub method: String,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub bearer_token: Option<String>,
}

impl std::fmt::Debug for WebhookPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookPayload")
            .field("method", &self.method)
            .field("account_id", &self.account_id)
            .field("url", &self.url.as_ref().map(|_| "<redacted>"))
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Successful webhook operation: commandResult code plus result object.
#[derive(Clone, Debug)]
pub(crate) struct WebhookOutcome {
    pub code: &'static str,
    pub result: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WebhookMethod {
    Get,
    Post,
    Delete,
}

impl WebhookMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Delete => "DELETE",
        }
    }

    /// Native API operation action name (used for auth_error.action).
    pub(crate) fn operation_action(self) -> &'static str {
        match self {
            Self::Get => "getWebhook",
            Self::Post => "setWebhook",
            Self::Delete => "deleteWebhook",
        }
    }
}

pub(crate) fn webhook_method(payload: &WebhookPayload) -> Result<WebhookMethod, ApiFailure> {
    match payload.method.trim().to_ascii_uppercase().as_str() {
        "GET" => Ok(WebhookMethod::Get),
        "POST" => Ok(WebhookMethod::Post),
        "DELETE" => Ok(WebhookMethod::Delete),
        _ => Err(validation_failure(
            "api_validation_failed",
            "webhook method must be GET, POST or DELETE",
        )),
    }
}

const MAX_WEBHOOK_URL_CHARS: usize = 2048;
const MAX_WEBHOOK_TOKEN_CHARS: usize = 4096;

fn validate_webhook_account_id(account_id: &str) -> Result<Option<String>, ApiFailure> {
    let account_id = account_id.trim();
    if account_id.is_empty() {
        return Ok(None);
    }
    if account_id.len() > 100
        || !account_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(validation_failure(
            "api_validation_failed",
            "accountId must contain 1..100 safe ASCII characters",
        ));
    }
    Ok(Some(account_id.to_string()))
}

fn validate_webhook_url(url: &str) -> Result<(), ApiFailure> {
    let invalid = || validation_failure("api_validation_failed", "Invalid webhook url");
    if url.is_empty() || url.chars().count() > MAX_WEBHOOK_URL_CHARS {
        return Err(invalid());
    }
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '`'))
    {
        return Err(invalid());
    }
    let rest = url
        .get(..8)
        .filter(|scheme| scheme.eq_ignore_ascii_case("https://"))
        .map(|_| &url[8..])
        .ok_or_else(invalid)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = if host.starts_with('[') {
        host.split(']')
            .next()
            .unwrap_or_default()
            .trim_start_matches('[')
    } else {
        host.split(':').next().unwrap_or_default()
    };
    if host.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

fn validate_webhook_token(token: &str) -> Result<(), ApiFailure> {
    if token.chars().count() > MAX_WEBHOOK_TOKEN_CHARS || token.chars().any(char::is_control) {
        return Err(validation_failure(
            "api_validation_failed",
            "Invalid webhook bearer token",
        ));
    }
    Ok(())
}

/// Recursively drops every key that contains "token" or "secret" (case-insensitive),
/// except the boolean marker `hasBearerToken`.
pub(crate) fn sanitize_webhook_value(value: &Value) -> Value {
    fn walk(value: &Value, depth: usize) -> Value {
        if depth > 16 {
            return Value::Null;
        }
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(key, _)| {
                        let lower = key.to_ascii_lowercase();
                        key.as_str() == "hasBearerToken"
                            || !(lower.contains("token") || lower.contains("secret"))
                    })
                    .map(|(key, value)| (key.clone(), walk(value, depth + 1)))
                    .collect(),
            ),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| walk(item, depth + 1)).collect())
            }
            other => other.clone(),
        }
    }
    walk(value, 0)
}

impl<T: ApiTransport> EasyBusyApiClient<T> {
    /// GET/POST/DELETE the company or account webhook. All validation happens before any request.
    pub(crate) fn webhook(&self, payload: &WebhookPayload) -> Result<WebhookOutcome, ApiFailure> {
        let method = webhook_method(payload)?;
        let account_id = validate_webhook_account_id(&payload.account_id)?;
        let body = if method == WebhookMethod::Post {
            let url = payload.url.as_deref().unwrap_or_default();
            validate_webhook_url(url)?;
            let mut body = json!({ "url": url });
            if let Some(token) = payload.bearer_token.as_deref().filter(|t| !t.is_empty()) {
                validate_webhook_token(token)?;
                body["bearerToken"] = json!(token);
            }
            Some(body)
        } else {
            None
        };
        let path = match account_id.as_deref() {
            None => format!(
                "/chats/v1/{}/webhook",
                percent_encode(&self.config.company_id)
            ),
            Some(account) => format!(
                "/chats/v1/{}/account/{}/webhook",
                percent_encode(&self.config.company_id),
                percent_encode(account)
            ),
        };
        let scope = if account_id.is_some() {
            "account"
        } else {
            "company"
        };
        // GET requires a JSON document (204 = not configured); POST/DELETE may answer empty.
        let response = if method == WebhookMethod::Get {
            self.request_json(method.as_str(), &path, body.as_ref())?
        } else {
            self.request(method.as_str(), &path, body.as_ref())?
        };
        ensure_success(&response).map_err(|mut error| {
            // Error bodies may echo the submitted webhook secret; never pass it back.
            let token = payload.bearer_token.as_deref().unwrap_or_default();
            error.message = redact_secret(&error.message, token, MIN_REDACTED_SECRET_CHARS);
            error.partial_result = error
                .partial_result
                .take()
                .map(|partial| sanitize_webhook_value(&sanitize_error(&partial, token, 0)));
            error
        })?;
        let mut result = json!({
            "scope": scope,
            "accountId": account_id,
        });
        // "Not configured" is a 204; an empty 200 on GET was already rejected as unauthorized.
        let empty = response.status == 204 || response.body.is_null();
        let code = match method {
            WebhookMethod::Get if empty => {
                result["configured"] = json!(false);
                "webhook_not_configured"
            }
            WebhookMethod::Get => {
                result["configured"] = json!(true);
                result["webhook"] = sanitize_webhook_value(&response.body);
                "webhook_loaded"
            }
            WebhookMethod::Post => {
                result["configured"] = json!(true);
                result["webhook"] = if empty {
                    Value::Null
                } else {
                    sanitize_webhook_value(&response.body)
                };
                "webhook_saved"
            }
            WebhookMethod::Delete => {
                result["configured"] = json!(false);
                "webhook_deleted"
            }
        };
        Ok(WebhookOutcome { code, result })
    }
}

/// Production answers an invalid access token with HTTP 200 and an empty body instead of 401.
fn require_json_body(response: &ApiResponse) -> Result<(), ApiFailure> {
    if response.status == 200 && response.body.is_null() {
        return Err(ApiFailure {
            code: "api_unauthorized",
            message: "Easy Busy API returned an empty HTTP 200 response where JSON is required; the access token is invalid or expired".to_string(),
            partial_result: Some(json!({"apiError": {"httpStatus": 200, "emptyBody": true}})),
        });
    }
    Ok(())
}

const MAX_DRAFT_TEXT_CHARS: usize = 4096;
const MAX_UNREAD_NAME_CHARS: usize = 200;
const MAX_UNREAD_ID_CHARS: usize = 100;

/// Text from the API or the page: control characters removed, length capped. Numbers are
/// accepted as their decimal text; anything else is `None`.
pub(crate) fn clean_text(value: Option<&Value>, max_chars: usize) -> Option<String> {
    let text = match value? {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    Some(
        text.chars()
            .filter(|character| !character.is_control())
            .take(max_chars)
            .collect(),
    )
}

/// `ChatProviderSource` as a name: "Telegram", "Telegram = 3" and 3 all become a plain token.
fn unread_provider_name(value: Option<&Value>) -> String {
    clean_text(value, 64)
        .map(|name| {
            name.split(" = ")
                .next()
                .unwrap_or_default()
                .trim()
                .chars()
                .filter(|character| character.is_ascii_alphanumeric() || *character == '_')
                .collect()
        })
        .unwrap_or_default()
}

fn unread_count(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

/// Shapes `GET /{companyId}/providers` (ProviderChatInfoModel[]) into the GetUnreadCounts
/// result. Only whitelisted, non-secret fields are copied; everything else is dropped.
pub(crate) fn shape_unread_counts(body: &Value) -> Result<Value, ApiFailure> {
    let entries = body.as_array().ok_or_else(|| {
        validation_failure(
            "api_invalid_response",
            "Expected an array of chat providers",
        )
    })?;
    let mut total = 0u64;
    let mut providers = Vec::new();
    let mut accounts = Vec::new();
    for entry in entries.iter().filter(|entry| entry.is_object()) {
        let provider = unread_provider_name(entry.get("provider"));
        let mut provider_sum = 0u64;
        for account in entry
            .get("accounts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|account| account.is_object())
        {
            let unread = unread_count(account.get("unreadChatCount")).unwrap_or(0);
            provider_sum = provider_sum.saturating_add(unread);
            let mut shaped = json!({
                "provider": provider,
                "accountId": clean_text(account.get("id"), MAX_UNREAD_ID_CHARS).unwrap_or_default(),
                "unreadChatCount": unread,
            });
            for (key, max) in [
                ("name", MAX_UNREAD_NAME_CHARS),
                ("identifier", MAX_UNREAD_ID_CHARS),
                ("status", 64),
            ] {
                if let Some(text) = account
                    .get(key)
                    .filter(|value| value.is_string())
                    .and_then(|value| clean_text(Some(value), max))
                {
                    shaped[key] = json!(text);
                }
            }
            accounts.push(shaped);
        }
        let provider_total =
            unread_count(entry.get("totalUnreadChatCount")).unwrap_or(provider_sum);
        total = total.saturating_add(provider_total);
        providers.push(json!({
            "provider": provider,
            "totalUnreadChatCount": provider_total,
        }));
    }
    Ok(json!({
        "totalUnreadChatCount": total,
        "providers": providers,
        "accounts": accounts,
    }))
}

/// `setDraft` IPC payload. Debug is hand-written so the draft text never reaches a log.
#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftPayload {
    pub provider: String,
    pub account_id: String,
    pub chat_id: String,
    #[serde(default)]
    pub text: String,
}

impl std::fmt::Debug for DraftPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DraftPayload")
            .field("provider", &self.provider)
            .field("account_id", &self.account_id)
            .field("chat_id", &self.chat_id)
            .field("text_chars", &self.text.chars().count())
            .finish()
    }
}

impl DraftPayload {
    /// The non-secret part of the result (never the text).
    pub(crate) fn result_identity(&self) -> Value {
        json!({
            "provider": self.provider,
            "accountId": self.account_id,
            "chatId": self.chat_id,
        })
    }

    /// Arguments of `window.easybusyHostApi.applyDraft` in the page.
    pub(crate) fn page_arguments(&self) -> Value {
        json!({
            "provider": self.provider,
            "accountId": self.account_id,
            "chatId": self.chat_id,
            "text": self.text,
        })
    }
}

/// Successful draft operation: commandResult code plus result object.
#[derive(Clone, Debug)]
pub(crate) struct DraftOutcome {
    pub code: &'static str,
    pub result: Value,
}

/// Defense in depth: the DLL validates the same rules before the command is sent.
fn validate_draft(payload: &DraftPayload) -> Result<(), ApiFailure> {
    let safe = |value: &str, max: usize| {
        !value.is_empty()
            && value.len() <= max
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    };
    if !safe(&payload.provider, 64) || payload.provider.contains('-') {
        return Err(validation_failure("invalid_provider", "Invalid provider"));
    }
    if !safe(&payload.account_id, 100) {
        return Err(validation_failure(
            "invalid_account_id",
            "Invalid accountId",
        ));
    }
    let digits = payload
        .chat_id
        .strip_prefix('-')
        .unwrap_or(&payload.chat_id);
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || payload.chat_id.parse::<i64>().is_err()
    {
        return Err(validation_failure(
            "invalid_chat_selection",
            "chatId must be an integer chat id (int64)",
        ));
    }
    if payload.text.chars().count() > MAX_DRAFT_TEXT_CHARS
        || payload
            .text
            .chars()
            .any(|c| (c <= '\u{1F}' || c == '\u{7F}') && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(validation_failure(
            "invalid_draft_text",
            "Draft text exceeds 4096 characters or contains control characters",
        ));
    }
    Ok(())
}

impl<T: ApiTransport> EasyBusyApiClient<T> {
    /// GET /{companyId}/providers, shaped into the unread-count result.
    pub(crate) fn unread_counts(&self) -> Result<Value, ApiFailure> {
        let path = format!(
            "/chats/v1/{}/providers",
            percent_encode(&self.config.company_id)
        );
        let response = self.request_json("GET", &path, None)?;
        ensure_success(&response)?;
        shape_unread_counts(&response.body)
    }

    /// Saves (POST, non-empty text) or clears (DELETE, empty text) the operator's draft.
    /// Only the `/message/draft` endpoint is used: this never sends a message.
    pub(crate) fn set_draft(&self, payload: &DraftPayload) -> Result<DraftOutcome, ApiFailure> {
        validate_draft(payload)?;
        let path = format!(
            "/chats/v1/{}/{}/account/{}/chat/{}/message/draft",
            percent_encode(&payload.provider),
            percent_encode(&self.config.company_id),
            percent_encode(&payload.account_id),
            percent_encode(&payload.chat_id),
        );
        let cleared = payload.text.is_empty();
        let response = if cleared {
            self.request("DELETE", &path, None)
        } else {
            // POST answers MessageDraftModel, so an empty 200 means an invalid token.
            self.request_json("POST", &path, Some(&json!({ "text": payload.text })))
        }
        .and_then(|response| ensure_success(&response).map(|_| response))
        .map_err(|mut error| {
            // Error bodies may echo the submitted text; never pass it back. A short draft
            // ("ok") is left alone: masking it would mangle the error text instead.
            error.message = redact_secret(&error.message, &payload.text, MIN_REDACTED_DRAFT_CHARS);
            error.partial_result = error.partial_result.take().map(|partial| {
                sanitize_value(&partial, &payload.text, MIN_REDACTED_DRAFT_CHARS, 0)
            });
            error
        })?;
        drop(response);
        let mut result = payload.result_identity();
        result["cleared"] = json!(cleared);
        Ok(DraftOutcome {
            code: if cleared {
                "draft_cleared"
            } else {
                "draft_saved"
            },
            result,
        })
    }
}

struct ContactResolution {
    contact: Value,
    created: bool,
}

struct ChatResolution {
    chat: Value,
    created: bool,
}

fn is_personal_phone_provider(provider: &str) -> bool {
    ["ViberPersonal", "Telegram"]
        .iter()
        .any(|known| provider.eq_ignore_ascii_case(known))
}

fn phone_chat_supported(payload: &ResolveIdentityPayload) -> bool {
    payload.identity.identity_type == "phone" && is_personal_phone_provider(&payload.provider)
}

/// ViberPersonal rejects a phone-only POST /chat for an unknown contact (HTTP 404).
fn contact_required_before_chat(payload: &ResolveIdentityPayload, contact: &Value) -> bool {
    payload.provider.eq_ignore_ascii_case("ViberPersonal")
        && value_as_string(contact.get("id"))
            .and_then(|id| id.parse::<i64>().ok())
            .is_none()
}

fn with_default_contact_name(payload: &ResolveIdentityPayload) -> ResolveIdentityPayload {
    let mut named = payload.clone();
    if named.contact_name.trim().is_empty() {
        named.contact_name = named.identity.value.clone();
    }
    named
}

fn telegram_username(value: &Value) -> Option<&str> {
    value
        .get("userName")
        .or_else(|| value.get("username"))
        .and_then(Value::as_str)
        .filter(|name| !name.trim_start_matches('@').is_empty())
}

fn username_eq(left: &str, right: &str) -> bool {
    left.trim_start_matches('@')
        .eq_ignore_ascii_case(right.trim_start_matches('@'))
}

fn validate_payload(payload: &ResolveIdentityPayload) -> Result<(), ApiFailure> {
    if payload.provider.trim().is_empty() {
        return Err(validation_failure(
            "invalid_provider",
            "provider must not be empty",
        ));
    }
    if payload.account_id.trim().is_empty() {
        return Err(validation_failure(
            "invalid_account_id",
            "accountId must not be empty",
        ));
    }
    if payload.identity.value.trim().is_empty() {
        return Err(validation_failure(
            "invalid_identity",
            "identity must not be empty",
        ));
    }
    if !matches!(
        payload.identity.identity_type.as_str(),
        "phone" | "username"
    ) {
        return Err(validation_failure(
            "invalid_identity",
            "identity.type must be phone or username",
        ));
    }
    if payload.identity.identity_type == "username"
        && payload.provider.eq_ignore_ascii_case("ViberPersonal")
    {
        return Err(validation_failure(
            "invalid_identity",
            "ViberPersonal supports only phone identity",
        ));
    }
    Ok(())
}

fn validation_failure(code: &'static str, message: &str) -> ApiFailure {
    ApiFailure {
        code,
        message: message.to_string(),
        partial_result: None,
    }
}

fn extract_items(body: &Value) -> Result<Vec<Value>, ApiFailure> {
    if let Some(items) = body.as_array() {
        return Ok(items.clone());
    }
    for field in ["items", "data", "result", "contacts", "chats"] {
        if let Some(items) = body.get(field).and_then(Value::as_array) {
            return Ok(items.clone());
        }
    }
    Err(ApiFailure {
        code: "api_invalid_response",
        message: "Expected an array response".to_string(),
        partial_result: None,
    })
}

fn contact_matches(contact: &Value, payload: &ResolveIdentityPayload) -> bool {
    if contact.get("notExists").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if let Some(provider) = contact.get("provider").and_then(Value::as_str) {
        if !provider.eq_ignore_ascii_case(&payload.provider) {
            return false;
        }
    }
    if let Some(account_id) = contact.get("accountId").and_then(Value::as_str) {
        if account_id != payload.account_id {
            return false;
        }
    }

    if payload.identity.identity_type == "phone" {
        contact
            .get("phoneNumber")
            .and_then(Value::as_str)
            .is_some_and(|phone| normalize_phone(phone) == normalize_phone(&payload.identity.value))
    } else {
        contact
            .get("userName")
            .or_else(|| contact.get("username"))
            .and_then(Value::as_str)
            .is_some_and(|username| {
                username
                    .trim_start_matches('@')
                    .eq_ignore_ascii_case(&payload.identity.value)
            })
    }
}

fn chat_matches(chat: &Value, contact: &Value, payload: &ResolveIdentityPayload) -> bool {
    if let Some(provider) = chat.get("provider").and_then(Value::as_str) {
        if !provider.eq_ignore_ascii_case(&payload.provider) {
            return false;
        }
    }
    if let Some(account_id) = chat.get("accountId").and_then(Value::as_str) {
        if account_id != payload.account_id {
            return false;
        }
    }
    if let Some(chat_type) = chat.get("chatType").or_else(|| chat.get("type")) {
        if !is_user_chat_type(chat_type) {
            return false;
        }
    }

    let contact_id = value_as_string(contact.get("id"));
    if let Some(expected_id) = contact_id.as_deref() {
        // Personal Viber/Telegram User results can omit phoneNumber/contactId. Compare scoped
        // API IDs, never an ID generated from the input phone, and require an explicit User type.
        if is_personal_phone_provider(&payload.provider)
            && chat
                .get("chatType")
                .or_else(|| chat.get("type"))
                .is_some_and(is_user_chat_type)
            && value_as_string(chat.get("id")).as_deref() == Some(expected_id)
        {
            return true;
        }
        for candidate in [
            chat.get("contactId"),
            chat.get("contact").and_then(|value| value.get("id")),
        ] {
            if value_as_string(candidate).as_deref() == Some(expected_id) {
                return true;
            }
        }
        for field in ["contacts", "users"] {
            if chat
                .get(field)
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        value_as_string(item.get("contactId").or_else(|| item.get("id"))).as_deref()
                            == Some(expected_id)
                    })
                })
            {
                return true;
            }
        }
    }

    if payload.identity.identity_type == "phone" {
        if phone_chat_supported(payload)
            && telegram_username(contact).is_some_and(|expected| {
                nested_strings(chat, "userName")
                    .into_iter()
                    .chain(nested_strings(chat, "username"))
                    .any(|name| username_eq(&name, expected))
            })
        {
            return true;
        }
        let expected = normalize_phone(&payload.identity.value);
        // Viber User chats may carry the number only as username.
        let username_fields = if phone_chat_supported(payload) {
            nested_strings(chat, "userName")
                .into_iter()
                .chain(nested_strings(chat, "username"))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        nested_strings(chat, "phoneNumber")
            .iter()
            .chain(username_fields.iter())
            .any(|value| normalize_phone(value) == expected)
    } else {
        nested_strings(chat, "userName")
            .into_iter()
            .chain(nested_strings(chat, "username"))
            .any(|value| {
                value
                    .trim_start_matches('@')
                    .eq_ignore_ascii_case(&payload.identity.value)
            })
    }
}

fn nested_strings(value: &Value, field: &str) -> Vec<String> {
    let mut result = Vec::new();
    collect_nested_strings(value, field, &mut result, 0);
    result
}

fn collect_nested_strings(value: &Value, field: &str, result: &mut Vec<String>, depth: usize) {
    if depth > 4 {
        return;
    }
    match value {
        Value::Object(object) => {
            if let Some(text) = object.get(field).and_then(Value::as_str) {
                result.push(text.to_string());
            }
            for nested in object.values() {
                collect_nested_strings(nested, field, result, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_nested_strings(item, field, result, depth + 1);
            }
        }
        _ => {}
    }
}

fn deduplicate_by_id(items: &mut Vec<Value>) {
    let mut seen = std::collections::HashSet::new();
    items.retain(|item| {
        value_as_string(item.get("id"))
            .map(|id| seen.insert(id))
            .unwrap_or(true)
    });
}

fn value_as_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn normalize_phone(phone: &str) -> String {
    phone
        .trim()
        .chars()
        .filter(|character| !matches!(character, ' ' | '\t' | '\r' | '\n' | '(' | ')' | '-' | '.'))
        .collect::<String>()
        .trim_start_matches('+')
        .to_string()
}

fn split_contact_name(name: &str) -> (String, Option<String>) {
    let mut parts = name.split_whitespace();
    let first_name = parts.next().unwrap_or_default().to_string();
    let last_name = parts.collect::<Vec<_>>().join(" ");
    (first_name, (!last_name.is_empty()).then_some(last_name))
}

fn ensure_success(response: &ApiResponse) -> Result<(), ApiFailure> {
    if (200..300).contains(&response.status) {
        return Ok(());
    }
    let code = match response.status {
        401 => "api_unauthorized",
        403 => "api_forbidden",
        409 => "api_conflict",
        422 | 400 => "api_validation_failed",
        429 => "api_rate_limited",
        408 | 504 => "api_timeout",
        500..=599 => "api_server_error",
        _ => "api_invalid_response",
    };
    Err(ApiFailure {
        code,
        message: response
            .body
            .get("message")
            .or_else(|| response.body.get("title"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("{s} (HTTP {})", response.status))
            .unwrap_or_else(|| format!("Easy Busy API returned HTTP {}", response.status)),
        partial_result: Some(json!({ "apiError": api_error_details(response) })),
    })
}

fn require_response_id(value: &Value, what: &str) -> Result<String, ApiFailure> {
    value_as_string(value.get("id"))
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            validation_failure(
                "api_invalid_response",
                &format!("{what} response does not contain a nonempty id"),
            )
        })
}

fn is_user_chat_type(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.as_i64() == Some(CHAT_TYPE_USER),
        Value::String(s) => matches!(
            s.split(" = ")
                .next()
                .unwrap_or(s)
                .to_ascii_lowercase()
                .as_str(),
            "user" | "0"
        ),
        _ => false,
    }
}

fn uncertain_post_result() -> Value {
    json!({"outcomeUnknown":true,"reconcileBeforeRetry":true})
}

/// Secrets shorter than this are not masked: they would mangle ordinary text.
const MIN_REDACTED_SECRET_CHARS: usize = 4;
/// Draft texts are user text, not random tokens: mask only from 8 characters.
const MIN_REDACTED_DRAFT_CHARS: usize = 8;

/// The forms in which a secret may come back: as given, trimmed, and without a `Bearer `
/// prefix. Longest first, so a longer form is masked whole.
fn redaction_needles(secret: &str, min_chars: usize) -> Vec<&str> {
    let trimmed = secret.trim();
    let mut needles = vec![secret, trimmed];
    if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("Bearer "))
    {
        needles.push(trimmed[7..].trim());
    }
    needles.retain(|needle| needle.chars().count() >= min_chars.max(1));
    needles.sort_by_key(|needle| std::cmp::Reverse(needle.len()));
    needles.dedup();
    needles
}

pub(crate) fn redact_secret(text: &str, secret: &str, min_chars: usize) -> String {
    let mut redacted = text.to_string();
    for needle in redaction_needles(secret, min_chars) {
        redacted = redacted.replace(needle, "<REDACTED>");
    }
    redacted
}

/// Error details safe to return: `token` masked (see `redaction_needles`), control characters
/// dropped, size bounded.
fn sanitize_error(value: &Value, token: &str, depth: usize) -> Value {
    sanitize_value(value, token, MIN_REDACTED_SECRET_CHARS, depth)
}

fn sanitize_value(value: &Value, secret: &str, min_chars: usize, depth: usize) -> Value {
    if depth > 4 {
        return Value::Null;
    }
    match value {
        Value::String(text) => {
            let redacted = redact_secret(text, secret, min_chars);
            Value::String(
                redacted
                    .chars()
                    .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                    .take(2048)
                    .collect(),
            )
        }
        Value::Array(values) => Value::Array(
            values
                .iter()
                .take(20)
                .map(|v| sanitize_value(v, secret, min_chars, depth + 1))
                .collect(),
        ),
        Value::Object(values) => Value::Object(
            values
                .iter()
                .take(30)
                .map(|(k, v)| (k.clone(), sanitize_value(v, secret, min_chars, depth + 1)))
                .collect(),
        ),
        v => v.clone(),
    }
}

fn api_error_details(response: &ApiResponse) -> Value {
    let mut result = json!({"httpStatus":response.status});
    for key in [
        "code",
        "codeNumber",
        "message",
        "detailCode",
        "detailCodeNumber",
        "title",
        "errors",
    ] {
        if let Some(value) = response.body.get(key) {
            result[key] = value.clone();
        }
    }
    result
}

/// A token that can go into the Authorization header: no CR/LF or other control characters.
fn header_safe_token(token: &str) -> bool {
    !token.chars().any(char::is_control)
}

// Keep the three-argument 1C Init contract. JWTs retain Bearer; opaque Console API tokens stay raw.
fn authorization_value(token: &str) -> String {
    let token = token.trim();
    if token
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("Bearer "))
    {
        return format!("Bearer {}", token[7..].trim());
    }
    let parts = token.split('.').collect::<Vec<_>>();
    let jwt = parts.len() == 3
        && parts[0].starts_with("eyJ")
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        });
    if jwt {
        format!("Bearer {token}")
    } else {
        token.to_string()
    }
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests;
