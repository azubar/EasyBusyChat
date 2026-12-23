# Контракт компоненти EasyBusyChat (Native API), 0.9.1

Довідник зовнішньої компоненти **EasyBusyChat** для **1С:Підприємство / BAS**: підключення, властивості, методи, події, асинхронні операції, ліміти та сумісність. Порядок обробки дзвінків, журнал і приклади регістра описано в [calls-guide.md](calls-guide.md).

Позначка «Версія» вказує, коли з'явився метод чи подія: **0.9.0** — нове в цьому випуску; порожньо або номер — було раніше. Нове у 0.9.0 порівняно з 0.8.6: метод `BeginStartCall` / `НачатьЗвонокПоЧату` та дев'ять подій `call_*` (включно з `call_summary`). Наявні методи, властивості, події та коди не змінено. Нове у 0.9.1: піктограма в області сповіщень, і хрестик вікна ховає його замість завершення процесу ([11](#11-потоки-та-життєвий-цикл)).

---

## 1. Підключення

Компонента — Windows Native API DLL (x86 і x64) для тонкого та товстого клієнта. Вікно чату — окремий процес `EasyBusyUI.exe` (вбудований у DLL) на Microsoft Edge WebView2. У вебклієнті та на Linux/macOS компонента не працює. Вимоги й встановлення розширення — у [installation.md](installation.md).

```bsl
// ДанныеМакета — двійкові дані DLL потрібної розрядності з макета розширення
// (EasyBusyChat_x32 або EasyBusyChat_x64).
ПутьКФайлу = ПолучитьИмяВременногоФайла("dll");
ДанныеМакета.Записать(ПутьКФайлу);

Если Не ПодключитьВнешнююКомпоненту(ПутьКФайлу, "EB", ТипВнешнейКомпоненты.Native) Тогда
	ВызватьИсключение "Не вдалося підключити компоненту";
КонецЕсли;

Компонента = Новый("AddIn.EB.EasyBusyChatAddIn");
```

Мінімальний запуск (глобальний або формовий клієнтський контекст; `Компонента` має жити стільки ж, скільки потрібне вікно):

```bsl
Компонента.УстановитьPushСобытия(Истина);
Если Компонента.Инициализация("https://api.easy-busy.cloud", ИдентификаторКомпании, ТокенДоступа) Тогда
	Компонента.НачатьОткрытие(); // результат — події "operation" та "reactReady"
Иначе
	Сообщить(Компонента.ПоследняяОшибка);
КонецЕсли;
```

Токен зберігайте в захищеному сховищі інформаційної бази, не в коді та не в журналах.

## 2. Властивості

Усі — лише для читання.

| Назва (EN) | Синонім | Тип | Опис |
|---|---|---|---|
| `Version` | `Версия` | Рядок | Версія DLL, наприклад `"0.9.1"` |
| `IsConnected` | `Подключено` | Булево | Є IPC-з'єднання з процесом вікна |
| `LastError` | `ПоследняяОшибка` | Рядок | Текст останньої помилки; очищається, коли операція завершується успішно |
| `LastOperationId` | `ИдентификаторПоследнейОперации` | Рядок | Ідентифікатор останньої операції, створеної викликом |

## 3. Як працюють виклики

- **Методи `Begin…` / `Начать…`** повертають `operationId` (рядок) і не чекають результату.
- **Методи без `Begin`, що повертають `Булево`,** теж асинхронні: `Истина` означає «прийнято до черги», а не «виконано». `Ложь` — вхід не пройшов перевірку, черга переповнена або компонента зупинена (див. `LastError`).
- **Методи без `Begin` і без значення** (`Close`, `Navigate`, `PostMessage`, `ExecuteScript`, `Resize`, `ShowTestNotification`, `MuteNotifications`, `DisableLog`) створюють таку саму операцію; помилку видно в `LastError`.
- Результат кожної операції — `GetOperationStatus(operationId)` або подія `operation` ([розділ 6](#6-асинхронні-операції-та-коди)). Помилка перевірки входу теж створює операцію зі станом `failed`.
- Не опитуйте статус у синхронному циклі: це блокує клієнт 1С. Використовуйте подію або обробник очікування.
- **Синхронні (без операції):** `Ping`, `GetLastEvent`, `GetOperationStatus`, `CancelOperation`, `GetConnectionState`, `GetDroppedEventCount`, `SetPushEventsEnabled`.
- Імена параметрів рядкові, якщо не вказано інше. «= ""» — параметр має значення за замовчуванням.
- Рядки, які повертають методи, не мають завершального `Символ(0)` (з 0.8.1).

### Спільні правила параметрів

| Параметр | Правило | Коди помилок |
|---|---|---|
| `provider` | Назва без урахування регістру або номер із таблиці нижче | `invalid_provider` |
| `accountId` | 1..100 символів `A-Z a-z 0-9 - _` (`OpenChat`: до 100 довільних символів) | `invalid_account_id`, `invalid_chat_selection` |
| `chatId` | Для чернетки, метаданих, призначення, тегів, прочитання та дзвінка — ціле число (int64). Для `OpenChat` — рядок до 256 символів | `invalid_chat_selection` |
| `identity` | Телефон у міжнародному форматі (`+380XXXXXXXXX`, пробіли, дужки, `-`, `.` відкидаються, до 30 символів; номер з `0` на початку не приймається) або username (`@name`, до 150 символів, без пробілів) | `invalid_identity`, `invalid_phone` |
| `contactName` | До 250 символів без керівних; порожнє — ім'ям стає телефон або username | `invalid_contact_name` |

| № | Провайдер | № | Провайдер |
|---|---|---|---|
| 1 | `TelegramBot` | 8 | `EchatViber` |
| 2 | `Instagram` | 9 | `WhatsAppPersonal` |
| 3 | `Telegram` | 10 | `ViberBusiness` |
| 4 | `Facebook` | 11 | `ViberPersonal` |
| 5 | `ViberBot` | 12 | `TikTok` |
| 6 | `WhatsApp` | 13 | `Signal` |
| 7 | `WebChat` | | |

- `ViberPersonal` приймає лише телефон. Для `Signal` передавайте телефон. Username лише з цифр (TikTok, Instagram) передавайте з `@`, інакше він вважається телефоном.
- `TikTok` приймається API-методами, але вебплагін його не підтримує: відкриття чату завершується помилкою приблизно за 10 с (`command_failed`, для `OpenChatByIdentity` — `chat_open_failed`; контакт і чат в API вже могли бути створені).

## 4. Методи

### 4.1. Життєвий цикл і вікно

| Метод (EN / RU) | Параметри | Повертає | Опис і помилки | Версія |
|---|---|---|---|---|
| `Init` / `Инициализация` | `apiBaseUrl`, `companyId`, `accessToken` | Булево | Обов'язковий перший виклик. `apiBaseUrl` — лише `https://api.easy-busy.cloud` (`invalid_api_base_url`); `companyId` — 1..100 `A-Z a-z 0-9 - _` (`invalid_company_id`); токен — непорожній, без керівних символів, до 960 КіБ (`invalid_access_token`). Повторний `Init` перезапускає запущений процес вікна з новою конфігурацією, закрите користувачем вікно не відкриває, очищає refresh-токен і список дій меню. Операція — `configure`, скасувати її не можна | |
| `Open` / `Открыть` | — | Булево | Запускає процес і показує вікно. `not_initialized`, `ui_extract_failed`, `ui_launch_failed`, `ui_exited`, `pipe_connect_timeout`, `config_send_failed` | |
| `BeginOpen` / `НачатьОткрытие` | — | Рядок | Те саме | |
| `Close` / `Закрыть` | — | — | Завершує процес вікна; генерує `shutdownCompleted`. `Init` лишається чинним | |
| `BeginClose` / `НачатьЗакрытие` | — | Рядок | Те саме | |
| `Resize` / `ИзменитьРазмер` | `left`, `top`, `width`, `height` (цілі) | — | Позиція і розмір вікна. `invalid_size`, якщо `width` чи `height` ≤ 0; потрібне запущене вікно (`ui_not_connected`) | |
| `BeginResize` / `НачатьИзменениеРазмера` | ті самі | Рядок | Те саме | |
| `Ping` / `Пинг` | — | Рядок | `"pong"`; перевіряє, що DLL відповідає | |

### 4.2. Чати й контакти

| Метод (EN / RU) | Параметри | Повертає | Опис і помилки | Версія |
|---|---|---|---|---|
| `OpenChat` / `ОткрытьЧат` | `accountId`, `provider`, `chatId` | Булево | **Порядок параметрів: спочатку `accountId`.** Відкриває вікно, чекає відмальовки та відповідного `chatOpened`. `not_initialized`, `invalid_chat_selection`, `invalid_provider`, `react_ready_timeout`, `chat_open_timeout` | |
| `BeginOpenChat` / `НачатьОткрытиеЧата` | ті самі | Рядок | Успіх — `chat_opened` | |
| `EnsureContact` / `ПолучитьИлиСоздатьКонтакт` | `provider`, `accountId`, `identity`, `contactName = ""` | Булево | Знаходить або створює контакт через API без показу вікна. Успіх — `contact_resolved`, `result` містить `contact` і `contactCreated` | |
| `BeginEnsureContact` / `НачатьПолучениеИлиСозданиеКонтакта` | ті самі | Рядок | Те саме | |
| `OpenChatByIdentity` / `ОткрытьЧатПоКонтакту` | `provider`, `accountId`, `identity`, `contactName = ""`, `chatType = 0` (ціле) | Булево | Знаходить або створює контакт і чат та відкриває його. `chatType` — лише `0` (`invalid_chat_type`). Успіх — `chat_opened` | |
| `BeginOpenChatByIdentity` / `НачатьОткрытиеЧатаПоКонтакту` | ті самі | Рядок | Те саме | |
| `Navigate` / `Навигация` | `hashOrUrl` | — | Хеш `#provider=…&accountid=…&chatid=…` або `http(s)`-URL із фрагментом; 1..4096 (`invalid_navigation`). Виконується після відмальовки сторінки; без вікна — `ui_not_connected` | |
| `BeginNavigate` / `НачатьНавигацию` | `hashOrUrl` | Рядок | Те саме | |
| `BeginStartCall` / `НачатьЗвонокПоЧату` | `provider`, `accountId`, `chatId`, `name` | Рядок | Відкриває у вікні підтвердження дзвінка, див. [4.8](#48-дзвінок-з-1с-beginstartcall). Синхронного варіанта немає | **0.9.0** |

Особливості `OpenChatByIdentity` / `EnsureContact`:

- `result` містить `provider`, `accountId`, `identityType`, `contact`, `chat`, `contactCreated`, `contactUpdated`, `chatCreated`, `opened`; за потреби `contactCreationSource`, `contactResolved:false` і `contactLookupWarning`.
- Помилка після часткового успіху повертає `contact`, `contactCreated`, `opened:false`. Не створюйте контакт повторно без перевірки.
- Інші коди: `api_lookup_incomplete`, `contact_id_unresolved`, `contact_identity_conflict`, `api_contact_id_invalid`.
- Повідомлення компонента ніколи не надсилає.

### 4.3. Вікно чату: дії, налаштування, повідомлення

| Метод (EN / RU) | Параметри | Повертає | Опис і помилки | Версія |
|---|---|---|---|---|
| `SetChatMenuActions` / `УстановитьМенюДействийЧата` | `actionsJson` | Булево | Пункти меню дій ([розділ 7](#7-дії-меню-чату-та-postmessage)). `not_initialized`, `invalid_chat_menu_actions` | |
| `SetWebPluginSettings` / `УстановитьНастройкиВебПлагина` | `settingsJson` | Булево | Мова, оформлення, поведінка ([розділ 8](#8-setwebpluginsettings)). `not_initialized`, `invalid_web_plugin_settings` | |
| `PostMessage` / `ОтправитьСообщение` | `jsonPayload` | — | Коректний JSON до 960 КіБ (`invalid_json`). Для відповідей `action_result` і `chat_actions`. Коли вікно підключене, йде окремою чергою і не чекає довгих операцій | |
| `BeginPostMessage` / `НачатьОтправкуСообщения` | `jsonPayload` | Рядок | Те саме | |
| `ExecuteScript` / `ВыполнитьСкрипт` | `script` | — | Виконує JavaScript у вікні; 1 байт..960 КіБ після JSON-екранування (`invalid_script`). Підтверджується лише синхронне виконання. Скрипт має доступ до сторінки з токеном — передавайте тільки власний код | |
| `BeginExecuteScript` / `НачатьВыполнениеСкрипта` | `script` | Рядок | Те саме | |
| `ShowTestNotification` / `ПоказатьТестовоеУведомление` | `title`, `body` | — | HTML5-сповіщення; разом до 64 КіБ (`invalid_json`). Показ залежить від `muted` і дозволу ОС | |
| `BeginShowTestNotification` / `НачатьПоказТестовогоУведомления` | ті самі | Рядок | Те саме | |
| `MuteNotifications` / `ОтключитьУведомления` | `mute` (Булево) | — | Те саме, що `SetWebPluginSettings({"muted":…})`; можна до відкриття вікна | |
| `BeginMuteNotifications` / `НачатьИзменениеУведомлений` | `mute` | Рядок | Те саме | |

### 4.4. Токени

| Метод (EN / RU) | Параметри | Повертає | Опис і помилки | Версія |
|---|---|---|---|---|
| `SetAccessToken` / `УстановитьТокенДоступа` | `accessToken` | Булево | Заміна токена без перезапуску; відкритий чат зберігається. `access_token_applied` (вікно підключене) або `access_token_stored`; `not_initialized`, `invalid_access_token` | |
| `BeginSetAccessToken` / `НачатьУстановкуТокенаДоступа` | `accessToken` | Рядок | Те саме | |
| `SetRefreshToken` / `УстановитьТокенОбновления` | `integrationClient`, `refreshToken` | Булево | `integrationClient` — узгоджений з EasyBusy ідентифікатор, 1..64 `A-Z a-z 0-9 _ . -`; `refreshToken` — 1..4096 без пробілів; `""` видаляє. Лише в пам'яті; `Init` очищає. Значення діє одразу. `refresh_token_set`, `refresh_token_cleared`, `invalid_refresh_token` | |
| `RefreshAccessToken` / `ОбновитьТокенДоступа` | — | Булево | Оновлює токен через API. `access_token_refreshed` і подія `token_refreshed`; `refresh_token_not_set`, `token_refresh_failed` і подія `auth_error` | |
| `BeginRefreshAccessToken` / `НачатьОбновлениеТокенаДоступа` | — | Рядок | Те саме | |

**Автоматичне оновлення.** Якщо refresh-токен задано, а API повернув помилку авторизації (операція компоненти або плагін), токен оновлюється один раз (не частіше разу на 60 с), надсилається `token_refreshed` (`source:"auto"`), операція повторюється. Невдача — `api_unauthorized` і `auth_error`. Основний рекомендований шлях — отримати новий токен у своїй інтеграції та викликати `SetAccessToken`.

**Профіль WebView2** (cookie, `localStorage`, дозвіл на мікрофон) визначається токеном, з яким запущено процес вікна: після перезапуску з новим токеном використовується інший профіль.

### 4.5. Вебхуки

`accountId = ""` — рівень компанії (`/chats/v1/{companyId}/webhook`), інакше — облікового запису (`…/account/{accountId}/webhook`). Вебхуки доставляє сервер EasyBusy незалежно від вікна.

| Метод (EN / RU) | Параметри | Повертає | Коди успіху | Версія |
|---|---|---|---|---|
| `GetWebhook` / `ПолучитьВебхук` | `accountId = ""` | Булево | `webhook_loaded`, `webhook_not_configured` | |
| `BeginGetWebhook` / `НачатьПолучениеВебхука` | `accountId = ""` | Рядок | те саме | |
| `SetWebhook` / `УстановитьВебхук` | `accountId`, `url`, `bearerToken = ""` | Булево | `webhook_saved` | |
| `BeginSetWebhook` / `НачатьУстановкуВебхука` | ті самі | Рядок | те саме | |
| `DeleteWebhook` / `УдалитьВебхук` | `accountId = ""` | Булево | `webhook_deleted` | |
| `BeginDeleteWebhook` / `НачатьУдалениеВебхука` | `accountId = ""` | Рядок | те саме | |

- `url` — лише абсолютний `https://` до 2048 символів (`invalid_webhook_url`). `bearerToken` — секрет вашого приймача, до 4096 символів (`invalid_webhook_token`); він не повертається й не пишеться в журнали.
- `result`: `{"configured":…, "scope":"company"|"account", "accountId":…, "webhook":{…}}`. Стан доставки (якщо API його надає): `enabled`, `createdAt`, `updatedAt`, `lastSuccessAt`, `lastFailureAt`, `lastError`, `consecutiveFailures`, `hasBearerToken`. API вимикає вебхук після серії невдалих доставок; повторний `SetWebhook` вмикає його.

### 4.6. Непрочитані, чернетка, метадані, призначення, теги

Усі потребують `Init`, виконуються через API без показу вікна, результат — у статусі операції. Кожен має варіант `Begin…` / `Начать…` з тими самими параметрами, що повертає `operationId`.

| Метод (EN / RU) | Begin (EN / RU) | Параметри | Код успіху |
|---|---|---|---|
| `GetUnreadCounts` / `ПолучитьКоличествоНепрочитанных` | `BeginGetUnreadCounts` / `НачатьПолучениеКоличестваНепрочитанных` | — | `unread_counts_loaded` |
| `SetDraft` / `УстановитьЧерновик` | `BeginSetDraft` / `НачатьУстановкуЧерновика` | `provider`, `accountId`, `chatId`, `text` | `draft_saved`, `draft_cleared` |
| `GetChatMetadata` / `ПолучитьМетаданныеЧата` | `BeginGetChatMetadata` / `НачатьПолучениеМетаданныхЧата` | `provider`, `accountId`, `chatId` | `chat_metadata_loaded` |
| `SetChatMetadata` / `УстановитьМетаданныеЧата` | `BeginSetChatMetadata` / `НачатьУстановкуМетаданныхЧата` | `provider`, `accountId`, `chatId`, `metadataJson` | `chat_metadata_saved` |
| `AssignChat` / `НазначитьЧат` | `BeginAssignChat` / `НачатьНазначениеЧата` | `provider`, `accountId`, `chatId`, `userIds` | `chat_assigned` |
| `UnassignChat` / `СнятьНазначениеЧата` | `BeginUnassignChat` / `НачатьСнятиеНазначенияЧата` | `provider`, `accountId`, `chatId`, `userIds` | `chat_unassigned` |
| `GetChatAssignment` / `ПолучитьНазначениеЧата` | `BeginGetChatAssignment` / `НачатьПолучениеНазначенияЧата` | `provider`, `accountId`, `chatId` | `chat_assignment_loaded`, `chat_not_assigned` |
| `AddChatTag` / `ДобавитьТегЧата` | `BeginAddChatTag` / `НачатьДобавлениеТегаЧата` | `provider`, `accountId`, `chatId`, `tag`, `color = ""` | `chat_tag_added` |
| `RemoveChatTag` / `УдалитьТегЧата` | `BeginRemoveChatTag` / `НачатьУдалениеТегаЧата` | `provider`, `accountId`, `chatId`, `tag` | `chat_tag_removed` |
| `GetTags` / `ПолучитьТеги` | `BeginGetTags` / `НачатьПолучениеТегов` | `query = ""` | `tags_loaded` |
| `GetCompanyUsers` / `ПолучитьПользователейКомпании` | `BeginGetCompanyUsers` / `НачатьПолучениеПользователейКомпании` | `query = ""` | `company_users_loaded` |
| `MarkChatRead` / `ОтметитьЧатПрочитанным` | `BeginMarkChatRead` / `НачатьОтметкуЧатаПрочитанным` | `provider`, `accountId`, `chatId` | `chat_marked_read` |

**Непрочитані.** `result`: `{totalUnreadChatCount, providers:[{provider,totalUnreadChatCount}], accounts:[{provider,accountId,name?,identifier?,status?,unreadChatCount}]}`.

**Чернетка.** Текст з'являється в полі введення, **надсилає його користувач**. `text` — до 4096 символів, з керівних дозволені лише переноси й табуляція (`invalid_draft_text`); `""` видаляє чернетку. `result`: `{provider, accountId, chatId, cleared, pageNotified, page}`; `page`: `shown`, `not_open`, `not_rendered`, `not_loaded`, `unavailable`, `error`, `no_response`, `unknown`.

```bsl
Компонента.УстановитьЧерновик("ViberPersonal", ИдентификаторУчетнойЗаписи, ИдентификаторЧата,
	"Посилання на оплату: " + Ссылка);
```

**Метадані** — словник «рядок → рядок» у чаті. API замінює його повністю, тому компонента читає, зливає та записує: рядок задає ключ, `null` видаляє, інші ключі зберігаються. 1..50 ключів за виклик, ключ 1..64 `A-Z a-z 0-9 _ . : -`, значення до 1024 символів (`invalid_chat_metadata`); після злиття до 100 ключів і 16 КБ (`chat_metadata_too_large`). Операція не атомарна; використовуйте власний префікс ключів (наприклад, `1c.`).

```bsl
Компонента.УстановитьМетаданныеЧата(Провайдер, УчетнаяЗапись, Чат,
	"{""1c.counterparty"":""" + Строка(Контрагент.УникальныйИдентификатор()) + """}");
```

**Призначення.** `userIds` — JSON-масив GUID, один GUID або список через `,`/`;`, 1..20, рядок до 64 КіБ (`invalid_user_ids`). `isSuccess:false` від API — `chat_assignment_rejected`. Ідентифікатори — з `GetCompanyUsers` (`{users:[{id,name,email}]}`).

**Теги.** `tag` — 1..64 символи, не починається з `system_`; `color` — `""`, `#RGB` або `#RRGGBB` (`invalid_chat_tag`). API зберігає теги в нижньому регістрі. `query` — до 100 символів (`invalid_query`).

### 4.7. Події, операції, діагностика

| Метод (EN / RU) | Параметри | Повертає | Опис |
|---|---|---|---|
| `GetLastEvent` / `ПолучитьПоследнееСобытие` | — | Рядок JSON | Наступна подія з черги (і видаляє її); `""` — черга порожня |
| `SetPushEventsEnabled` / `УстановитьPushСобытия` | `enabled` (Булево) | — | Доставка подій через `ExternalEvent`; за замовчуванням вимкнена |
| `GetDroppedEventCount` / `ПолучитьЧислоПотерянныхСобытий` | — | Рядок | Кількість втрачених подій |
| `GetOperationStatus` / `ПолучитьСтатусОперации` | `operationId` | Рядок JSON | Знімок операції |
| `CancelOperation` / `ОтменитьОперацию` | `operationId` | Булево | Скасування; `Ложь` для завершеної, невідомої та `configure` |
| `GetConnectionState` / `ПолучитьСостояниеПодключения` | — | Рядок JSON | `{generation, connected, readiness:{processStarted,pipeConnected,webviewReady,reactReady,chatOpened}, pushEventsEnabled, droppedEvents, lastError}` |
| `EnableLog` / `ВключитьЛог` | `filePath = ""` | Булево | Журнали DLL і вікна (за замовчуванням вимкнені); `log_enable_failed` |
| `DisableLog` / `ОтключитьЛог` | — | — | Вимикає журнали |

### 4.8. Дзвінок з 1С: `BeginStartCall`

```
BeginStartCall(provider, accountId, chatId, name): Рядок (operationId)
НачатьЗвонокПоЧату(Провайдер, ИдентификаторУчетнойЗаписи, ИдентификаторЧата, Имя)
```

> **Увага.** Віддалений вебплагін не має документованого API для дзвінків. Метод використовує **внутрішню будову** плагіна, тому оновлення плагіна на боці сервісу може припинити його роботу без змін у компоненті (операція завершиться `calls_not_supported` або `call_failed`). Компонента **не дзвонить сама**: вона лише відкриває вікно підтвердження плагіна, а дзвінок починається, коли користувач натисне кнопку у вікні.

- `provider` — лише `Telegram`, `ViberPersonal`, `WhatsAppPersonal` (`calls_not_supported`); `chatId` — ціле число; `name` — підпис абонента, до 200 символів без керівних (`invalid_contact_name`), може бути `""` (тоді показується `chatId`). Значення за замовчуванням немає.
- Вікно відкривається (або показується), компонента чекає відмальовки до 30 с.
- Дзвінки мають бути увімкнені сервісом для облікового запису; режим вікна — `workspace`.

| Код | Стан | Значення |
|---|---|---|
| `call_confirmation_shown` | `completed` | Користувач бачить підтвердження. **Це не означає, що дзвінок почався** — чекайте `call_outgoing` |
| `call_busy` | `failed` | Уже триває інший дзвінок |
| `calls_unavailable` | `failed` | Дзвінки не увімкнені для облікового запису |
| `calls_not_supported` | `failed` | Провайдер, плагін або вигляд вікна не підтримують дзвінки |
| `page_not_ready` | `failed` | Сторінка чату ще не готова |
| `call_failed` | `failed` | Сторінка не відповіла або відповіла помилкою |

Можливі також `not_initialized`, `invalid_provider`, `invalid_account_id`, `invalid_chat_selection`, коди відкриття вікна, `react_ready_timeout`, `ui_disconnected`, `api_timeout`, `api_busy`.

```bsl
ИдентификаторОперации = Компонента.НачатьЗвонокПоЧату(
	"ViberPersonal", ИдентификаторУчетнойЗаписи, ИдентификаторЧата, ИмяКонтакта);
// Результат — подія "operation" з action = "startCall".
```

Якщо вхідний дзвінок замінює відкрите вікно підтвердження, надходить `call_confirmation_closed` — повторіть дзвінок пізніше.

## 5. Зовнішні події

### 5.1. Доставка

| Режим | Як отримати | Формат |
|---|---|---|
| Push (`SetPushEventsEnabled(Истина)`) | `ОбработкаВнешнегоСобытия(Источник, Событие, Данные)` | `Источник = "EasyBusyChat"`, `Событие` — назва, `Данные` — JSON **самого payload** |
| Pull | `GetLastEvent()` | `{"event":"…","payload":{…}}` |

Ставте невідомі події та поля в розряд таких, що ігноруються: набір може розширюватися. Відсутні значення поле може не містити або містити `null`.

### 5.2. Події компоненти та вікна

| Подія | `payload` | Коли |
|---|---|---|
| `operation` | `operationId, generation, action, state, code, message, result?, timestamp` | Зміна стану будь-якої операції |
| `commandResult` | `operationId, success, code, message?, result?` | Службова відповідь вікна на команду. Використовуйте `operation` |
| `webviewReady` | `href, readyState, timestamp, generation, configReady, source, reason?` | Сторінка вікна (пере)ініціалізується |
| `reactReady` | `href, readyState, timestamp, generation, companyId, hash` | Плагін відмальовано |
| `navigationCompleted` | `href, readyState, timestamp, generation, companyId, hash` | Разом із `reactReady` |
| `chatOpened` | `href, readyState, timestamp, generation, provider, accountId, chatId, metadata?` | Відкрито чат (може повторюватися для того самого чату) |
| `chat_closed` | `provider, accountId, chatId, generation` | Користувач залишив чат. Власне перевідкриття компонентою не повідомляється |
| `chat_action` | `reqId, actionId, serverState?, provider, accountId, chatId, chat, contact, metadata?` | Натиснуто дію меню; потрібна відповідь ([розділ 7](#7-дії-меню-чату-та-postmessage)). Склад `chat` і `contact` визначає плагін |
| `chat_actions_request` | `reqId, chat, contact, provider, accountId, chatId, generation` | Запит динамічних дій (`dynamicChatActions`) |
| `notification` | `eventType, title, text, chatId, provider, accountId, raw` | Сповіщення плагіна (нове повідомлення та інші). Посилання входу в обліковий запис з `raw` вилучається |
| `unread_changed` | `reason` (`notification`\|`chat_opened`\|`chat_closed`), `provider, accountId, chatId, generation, totalUnreadChatCount, providers, accounts` або `countsError` | Лише коли `unreadChangedDebounceMs > 0` |
| `auth_error` | `source` (`api`\|`plugin`\|`refresh`), `code`, `status?`, `action?`, `apiCode?` | Помилка авторизації. Токенів і URL не містить |
| `token_refreshed` | `accessToken, refreshToken?, source` (`manual`\|`auto`) | Токен оновлено. **Єдина подія з секретами:** збережіть їх захищено, не пишіть у журнал |
| `plugin_load_error` | `stage` (`loader`\|`timeout`\|`render`), `message`, `generation` | Плагін не завантажився. Один раз на спробу; при мережевій помилці компонента повторює через 5, 10, 20, 40 с, далі щохвилини |
| `error` | `code, message?` | `chat_initialization_failed`; помилки каналу `pipe_read_failed`, `frame_too_large`, `invalid_utf8` |
| `calls_changed` | `provider?, accountId?, generation, timestamp` | Змінився стан дзвінків облікового запису. Не містить напрямку й абонента |
| `microphone_unavailable` | `reason` (`denied`\|`not_found`\|`failed`), `generation, timestamp` | Плагін не отримав мікрофон |
| `shutdownCompleted` | `generation` | Завершено `Close` |

Назви `browserReady`, `hostClosed`, `action_result` зарезервовано в білому списку каналу; поточна версія вікна їх не надсилає.

```json
{"reqId":7,"actionId":"crm:create_lead","serverState":{"documentKind":"Lead"},
 "provider":"viberpersonal","accountId":"00000000-0000-0000-0000-000000000000","chatId":"100500"}
```

### 5.3. Події дзвінків (0.9.0)

Компонента формує їх, **спостерігаючи за запитами самого вебплагіна** до API (вона нічого не надсилає й не змінює). Це залежить від внутрішньої поведінки плагіна, тому події є найкращою доступною інформацією, а не гарантованим журналом:

- надходять лише поки процес вікна запущений і сторінка з дзвінками завантажена (вікно може бути прихованим);
- вхідний дзвінок бачить кожне робоче місце з цим обліковим записом — ведіть журнал за `callId`;
- після перезавантаження сторінки пам'ять про вже повідомлені кроки втрачається, можливі пропуски;
- під навантаженням події сторінки можуть відкидатися. Для повноти звіряйтеся з історією API (див. [calls-guide.md](calls-guide.md)).

| Подія | Коли | Особливі поля |
|---|---|---|
| `call_incoming` | З'явилася пропозиція вхідного дзвінка | `callId` — **ідентифікатор пропозиції**, не дзвінка; `direction`, `expiresAt` |
| `call_offer_closed` | Пропозиція зникла, а цей пристрій її не прийняв | `state`: `rejected` (відхилено тут), `withdrawn` (зникла), `expired` |
| `call_outgoing` | Почато вихідний дзвінок | `answeredHere:false`, `startedAt` |
| `call_answered` | Вхідний прийнято на цьому пристрої | `answeredHere:true`, `callId` — дзвінка, `offerId` — пропозиції з `call_incoming` |
| `call_connected` | З'єднано | `connectedAt` |
| `call_ended` | Дзвінок завершився (`state`: `ended`, `failed`, `cancelled`, `gone`, `missed`, `rejected`, `closed`) | `durationSec` (0 — не з'єднувались), `error?`, `recordingState?` |
| `call_recording` | Після `call_ended` визначився стан запису | `recordingState`: `ready`, `partial_ready`, `not_recorded`, `failed` |
| `call_summary` | Підсумок дзвінка, для запису в журнал | див. нижче |
| `call_confirmation_closed` | Вхідний замінив вікно підтвердження вихідного, відкрите `BeginStartCall` (протягом 60 с) | `provider, accountId, chatId, reason:"incoming_call"` |

**Спільні поля** (`call_*`, крім `call_confirmation_closed`; присутні, якщо відомі): `callId, offerId, provider, accountId, chatId, direction, number, name, state, error, recordingState, createdAt, startedAt, connectedAt, endedAt, expiresAt, answeredHere, generation, timestamp`. Значення рядкові, крім `answeredHere` (Булево), `generation`, `timestamp` (мс), `durationSec`, `ringSec` (числа). Часи — рядки з даних сервісу (або ISO-8601, якщо їх сформувала сторінка). `direction` у проміжних подіях береться з відповіді сервісу, тому враховуйте обидві форми: `in`/`incoming`, `out`/`outgoing`. Для `Telegram` `number` — ідентифікатор користувача, а не телефон.

**`call_summary`** формується з історії дзвінків і картки чату через кілька секунд після завершення (повторні спроби приблизно 3 с + 3 с + 6 с):

| Поле | Значення |
|---|---|
| `callId` | Ідентифікатор дзвінка |
| `offerId?` | Пропозиція, якщо дзвінок вхідний |
| `provider, accountId, companyId, chatId` | Адреса |
| `direction?` | `in` \| `out` |
| `result` | `answered`, `missed`, `no_answer`, `cancelled`, `rejected`, `failed` |
| `contactName?, contactPhone?` | З картки чату або запиту; для Telegram телефон лише з картки |
| `messageId?` | Повідомлення чату про дзвінок |
| `startedAt, connectedAt?, endedAt?` | Часи |
| `ringSec, durationSec` | Секунди очікування й розмови |
| `hasRecording` | Запис готовий (повністю або частково) |
| `source` | `history` — знайдено в історії; `page` — лише те, що бачило вікно |

Обмеження: якщо пропозиція зникла, а запис в історії ще не завершений (наприклад, відповіли на іншому робочому місці й розмова триває), `call_summary` на цьому пристрої не надійде.

```json
{"callId":"101","provider":"ViberPersonal","accountId":"00000000-0000-0000-0000-000000000000",
 "companyId":"demo-company","chatId":"100500","direction":"out","result":"answered",
 "contactName":"Тестовий контакт","contactPhone":"380000000000",
 "startedAt":"2030-01-01T10:00:00Z","connectedAt":"2030-01-01T10:00:05Z","endedAt":"2030-01-01T10:01:05Z",
 "ringSec":5,"durationSec":60,"hasRecording":false,"source":"history",
 "generation":1,"timestamp":1893492070000}
```

### 5.4. Послідовність

```mermaid
sequenceDiagram
    participant BAS as 1С / BAS
    participant DLL as EasyBusyChat.dll
    participant UI as EasyBusyUI (WebView2)
    participant API as EasyBusy

    BAS->>DLL: Новий AddIn, SetPushEventsEnabled(Істина)
    BAS->>DLL: Init(apiBaseUrl, companyId, token)
    DLL-->>BAS: Істина (прийнято)
    DLL-->>BAS: operation configure completed
    BAS->>DLL: BeginOpenChat(accountId, provider, chatId)
    DLL-->>BAS: operationId
    DLL->>UI: запуск, setConfig, open, navigate
    UI->>API: вебплагін
    UI-->>DLL: reactReady, chatOpened
    DLL-->>BAS: reactReady, chatOpened
    DLL-->>BAS: operation openChat completed (chat_opened)
    UI-->>BAS: chat_action (reqId)
    BAS->>DLL: PostMessage(action_result, reqId)
    DLL->>UI: відповідь
```

### 5.5. Приклад обробника

```bsl
&НаКлиенте
Процедура ОбработкаВнешнегоСобытия(Источник, Событие, Данные)

	Если Источник <> "EasyBusyChat" Тогда
		Возврат;
	КонецЕсли;

	Чтение = Новый ЧтениеJSON;
	Чтение.УстановитьСтроку(Данные);
	Пейлоад = ПрочитатьJSON(Чтение, Истина); // Соответствие
	Чтение.Закрыть();

	Если Событие = "chat_action" Тогда
		Ответ = Новый Структура("event, reqId, success", "action_result", Пейлоад.Получить("reqId"), Истина);
		Запись = Новый ЗаписьJSON;
		Запись.УстановитьСтроку();
		ЗаписатьJSON(Запись, Ответ);
		Компонента.ОтправитьСообщение(Запись.Закрыть());
	ИначеЕсли Событие = "call_summary" Тогда
		// Записати дзвінок один раз за callId, див. calls-guide.md
	ИначеЕсли Событие = "microphone_unavailable" Тогда
		ПоказатьПредупреждение(, "Немає доступу до мікрофона. Перевірте дозвіл у Windows.");
	КонецЕсли;

КонецПроцедуры
```

У режимі Pull читайте `GetLastEvent()` в обробнику очікування, доки не повернеться `""`, і беріть дані з поля `payload`.

## 6. Асинхронні операції та коди

```json
{"operationId":"op-1234-5","generation":1,"action":"openChat","state":"completed",
 "code":"chat_opened","message":"…","result":{},"timestamp":1893492000000}
```

Стани: `queued` → `running` → `completed` | `failed` | `cancelled` | `timed_out`. Невідомий або вже витіснений ідентифікатор: `state:"unknown"`, `code:"operation_not_found"`. Зберігається близько 512 останніх операцій.

Поле `action`: `configure` (`Init`; локальна відмова перевірки — `init`), `open`, `close`, `navigate`, `postMessage`, `executeScript`, `resize`, `showNotification`, `mute`, `setChatMenuActions`, `setWebPluginSettings`, `openChat`, `ensureContact`, `openChatByIdentity`, `startCall`, `setAccessToken`, `setRefreshToken`, `refreshAccessToken`, `getWebhook`, `setWebhook`, `deleteWebhook`, `getUnreadCounts`, `setDraft`, `getChatMetadata`, `setChatMetadata`, `assignChat`, `unassignChat`, `getChatAssignment`, `addChatTag`, `removeChatTag`, `getTags`, `getCompanyUsers`, `markChatRead`, `enableLog`, `disableLog`.

`CancelOperation` не відкочує вже застосоване. Для `running` результат — `{"outcomeUnknown":true,"reconcileBeforeRetry":true}`. Так само після `api_timeout`: перед повтором звірте стан (запит міг дійти до сервера).

### Загальні коди

| Код | Значення |
|---|---|
| `command_applied` | Вікно застосувало команду |
| `not_initialized` | Не викликано `Init` |
| `queue_full`, `worker_stopped` | Черга переповнена; компонента зупинена |
| `cancelled` | Скасовано |
| `ui_not_connected`, `ui_disconnected` | Вікно не запущене; з'єднання розірвано |
| `ui_extract_failed`, `ui_launch_failed`, `ui_exited`, `pipe_connect_timeout`, `config_send_failed`, `pipe_write_failed` | Помилки запуску вікна та каналу |
| `command_ack_timeout` | Вікно не підтвердило команду за 30 с |
| `command_failed` | Обробник сторінки завершився помилкою |
| `react_ready_timeout`, `chat_open_timeout`, `chat_open_failed` | Плагін не відмалювався; чат не відкрився |
| `result_too_large` | Результат не вміщується в 1 МіБ |
| `api_unauthorized` | 401, або HTTP 200 з порожнім тілом там, де очікувався JSON |
| `api_forbidden`, `api_conflict`, `api_validation_failed`, `api_rate_limited` | 403, 409, 400/422, 429 |
| `api_timeout`, `api_server_error`, `api_invalid_response` | Тайм-аут, 5xx, неочікувана відповідь (зокрема 3xx) |
| `api_network_error`, `api_tls_error` | Мережа; TLS |
| `api_busy` | Понад 16 одночасних API-операцій у процесі вікна |

Коди перевірки входу наведено біля методів.

## 7. Дії меню чату та PostMessage

`SetChatMenuActions` приймає JSON-масив 0..20 дескрипторів (`[]` — прибрати всі). Будь-яка помилка відхиляє весь виклик, попередній список лишається.

| Поле | Обмеження |
|---|---|
| `id` (обов'язкове) | 1..64 `A-Z a-z 0-9 _ . : -`, унікальне |
| `label` | до 200; обов'язкове для нестандартних `id`; `""` — лише разом з `htmlIcon` |
| `description` | до 500 |
| `htmlIcon` | до 8192 символів HTML/SVG |
| `variant` | `default`, `destructive`, `outline`, `secondary`, `ghost`, `link` |
| `htmlClass` | до 200, `A-Z a-z 0-9 _ -` і пробіли |
| `htmlId` | 1..100, починається з літери; `A-Z a-z 0-9 _ - : .` |
| `serverState` | будь-який JSON до 16384 байт; повертається в `chat_action` |

Інші поля й керівні символи заборонені (в `htmlIcon` дозволені переноси й табуляція). Стандартні `id` `view_contact`, `create_contact`, `link_contact`, `create_opportunity` мають підписи за замовчуванням. Логіку дії реалізує 1С. Список можна змінити після відмальовки без перемонтування плагіна.

```json
[{"id":"view_contact"},
 {"id":"crm:create_lead","label":"Створити лід","serverState":{"documentKind":"Lead"}}]
```

**Відповідь на `chat_action`** (протягом 30 с, інакше дія вважається невдалою; не більше 128 незавершених):

```json
{"event":"action_result","reqId":7,"success":true,"payload":{}}
{"event":"action_result","reqId":7,"success":false,"error":"Контакт не знайдено"}
```

Якщо `payload.contact` — об'єкт моделі контакту EasyBusy, плагін оновлює контакт чату. Зміна чату чи конфігурації відхиляє незавершені дії.

**Динамічні дії** (`dynamicChatActions:true`): на `chat_actions_request` відповідайте

```json
{"event":"chat_actions","reqId":12,"actions":[{"id":"view_contact"}]}
```

Без відповіді за `dynamicChatActionsTimeoutMs`, з некоректною відповіддю або `"success":false` використовується статичний список. Не передавайте `Неопределено` у полях дескриптора — воно стає `null`.

## 8. SetWebPluginSettings

JSON-об'єкт до 64 КіБ; усі поля необов'язкові, оновлення часткове (`theme.colors` зливається за ключами). `null`, невідоме поле, неправильний тип чи значення → `Ложь`, `invalid_web_plugin_settings`, стан не змінюється. Налаштування належать екземпляру компоненти: переживають `Close`/`Open` і повторний `Init`.

| Поле | Значення | За замовчуванням |
|---|---|---|
| `lang` | `uk-UA`, `pl-PL`, `en-US`, `ru-RU`, `kk-KZ`, `es-ES` (для `kk-KZ` плагіну передається `ru-RU`) | `uk-UA` |
| `muted` | Булево: вимикає спливаючі сповіщення (не мелодію та вікно дзвінка) | `false` |
| `notificationSound` | Булево: звук нових повідомлень; після відмальовки діє з наступного монтування | налаштування плагіна |
| `theme.colors` | ключі нижче; `#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA` або `"H S% L%"` | тема плагіна |
| `theme.logoUrl`, `theme.websiteUrl` | `https://` URL до 2048 | плагіна |
| `theme.fontFamily` | CSS-список шрифтів до 200; шрифт має бути в системі | плагіна |
| `view` | `workspace` \| `conversation` (у `conversation` немає дзвінків) | плагіна |
| `chatActionsLayout` | `dropdown` \| `inline` | плагіна |
| `chatActionsLabel` | 1..100 | плагіна |
| `noProvidersMessageText` | 1..500 | плагіна |
| `productType` | `Chat` \| `Crm` | плагіна |
| `changeTitleOnNewMessage` | Булево | плагіна |
| `dynamicChatActions` | Булево | `false` |
| `dynamicChatActionsTimeoutMs` | ціле 500..10000 | `3000` |
| `unreadChangedDebounceMs` | `0` (вимкнено) або 500..60000 | `0` |
| `authMode` | `memory` \| `legacy-storage` (токен також у `localStorage` профілю); діє з наступного монтування | `memory` |
| `pluginUrl` | `https://` URL завантажувача без порту й логіна; `""` — вбудований | вбудований |
| `cspSources` | до 50 джерел `https://хост`, `https://*.хост`, `wss://хост`, `wss://*.хост`; масив замінює попередній | — |

Ключі кольорів: `navigationBackground`, `navigationForeground`, `headerBackground`, `headerForeground`, `bodyBackground`, `bodyForeground`, `chatBodyBackground`, `chatBodyForeground`, `chatHeaderBackground`, `chatHeaderForeground`, `chatListBackground`, `chatListForeground`, `chatListItemBackground`, `chatListItemForeground`, `searchBackground`, `searchForeground`, `messageInputBackground`, `messageInputForeground`, `background`, `foreground`, `card`, `cardForeground`, `popover`, `popoverForeground`, `primary`, `primaryForeground`, `secondary`, `secondaryForeground`, `muted`, `mutedForeground`, `accent`, `accentForeground`, `destructive`, `destructiveForeground`, `border`, `input`, `ring`.

- Коди: `web_plugin_settings_stored` (вікно не відкрите; `result`: `lang`, `effectiveLang`, `rendered:false`, `appliedOnFirstRender:true`) або `web_plugin_settings_applied`.
- `pluginUrl` — це скрипт у вікні з токеном доступу: задавайте лише довірені адреси. Зміна `pluginUrl`/`cspSources` після завантаження перезавантажує сторінку (`reloadScheduled:true`; під час дзвінка — після нього, не довше 2 годин; не більше 3 разів за хвилину).

```bsl
Компонента.УстановитьНастройкиВебПлагина("{""lang"":""uk-UA"",""unreadChangedDebounceMs"":2000}");
```

## 9. Мікрофон і дзвінки у вікні

- Дзвінки (WebRTC, лише аудіо) реалізує вебплагін для `ViberPersonal`, `WhatsAppPersonal`, `Telegram`, коли сервіс дозволяє їх для облікового запису, і лише при `view:"workspace"`.
- Почати чи прийняти дзвінок можна тільки у вікні плагіна (з 1С — лише відкрити підтвердження, [4.8](#48-дзвінок-з-1с-beginstartcall)).
- Дозвіл на мікрофон запитує WebView2; компонента не надає його сама. У Windows має бути дозволений доступ класичних програм до мікрофона. Камера й геолокація заборонені.
- `OpenChat`, `Navigate`, `SetChatMenuActions`, `SetAccessToken`, `SetWebPluginSettings` не обривають дзвінок; `Close`, «Вийти» в меню піктограми, повторний `Init`, зміна компанії та `view:"conversation"` — обривають. Хрестик вікна дзвінок не обриває: вікно лише ховається.

## 10. Ліміти й тайм-аути

| Що | Значення |
|---|---|
| Черга команд; окрема черга відповідей `PostMessage` | по 256 |
| Очікування запуску вікна / відмальовки / підтвердження / відкриття чату | по 30 с; навігація повторюється один раз через 12 с |
| API-операція | 30 с у DLL; 25 с на запити вікна |
| Одночасні API-операції у вікні | 16 |
| Черга подій Pull | 1000 (у режимі Push — останні 100) |
| Черга Push | 1000; завершальні стани операцій і помилки витісняються останніми |
| Кадр IPC | 1 МіБ; повідомлення сторінки — до 256 КіБ |
| Вхідний JSON/скрипт/токен | 960 КіБ; налаштування — 64 КіБ |
| Відповідь API | до 4 МіБ; пошук контакту/чату — до 100 сторінок по 100 |
| Журнал | 5 МіБ і одна резервна копія |

У режимі Push `GetDroppedEventCount` рахує лише втрати push-доставки.

## 11. Потоки та життєвий цикл

- Виклики 1С лише ставлять команду в чергу; виконує її один фоновий потік **по черзі**. Довга операція затримує наступні (крім відповідей `PostMessage` при підключеному вікні). Скасуйте її `CancelOperation`, якщо вона не потрібна.
- `ExternalEvent` викликається з фонового потоку компоненти; платформа доставляє подію в обробник клієнта. Події, що виникли до `Init`, чекають на з'єднання з хостом.
- Кожен екземпляр має власний стан, канал і процес вікна. Журнал DLL спільний для процесу 1С.
- Зберігайте посилання на об'єкт: його знищення (завершення компоненти) зупиняє потоки та закриває вікно; команди, що ще в черзі, не виконуються.
- Поки працює процес вікна, в області сповіщень є піктограма з кількістю непрочитаних чатів (після `Init`; оновлюється кожні 30 с і після подій чату). Та сама позначка накладається на кнопку вікна в панелі завдань.
- Хрестик вікна лише ховає його: `Подключено` лишається `Істина`, `Open`/`OpenChat` показують вікно знову. Якщо піктограму створити не вдалося, хрестик завершує процес.
- Після «Вийти» в меню піктограми `Подключено = Ложь`; наступний `Open`/`OpenChat` запустить процес знову. Події про це компонента не надсилає.
- Процес вікна прив'язаний до процесу 1С: після аварійного завершення клієнта прихованих вікон не лишається.

## 12. Платформа, безпека, сумісність

### 12.1. Процес вікна і канал

Ім'я іменованого каналу містить випадкову частину; DLL підключається лише до процесу, який сама запустила (перевірка PID), віддалені клієнти каналу відхиляються. Сторінка та вебплагін не можуть підробити результат операції 1С. Зовнішні посилання відкриваються в системному браузері; завантаження файлів — через діалог «Зберегти як».

### 12.2. Токени та журнали

Токени не пишуться в журнали й результати операцій; виняток для передачі в 1С — подія `token_refreshed`. За `authMode:"memory"` токен не зберігається в `localStorage`. Невикористовувані профілі WebView2 (30 днів), старі папки вікна в `%LOCALAPPDATA%\EasyBusyChat\bin` (30 днів) і журнали вікна (7 днів) видаляються.

### 12.3. CSP

Вікно дозволяє мережеві з'єднання лише з доменами `easy-busy.chat`, `easy-busy.cloud`, `easy-busy.com` та піддоменами (і кількома публічними CDN/шрифтами); додаткові джерела — через `cspSources`.

### 12.4. Мережа

HTTP-запити — через WinHTTP, TLS; перенаправлення заборонені, щоб `Authorization` не пішов на іншу адресу.

### 12.5. Сумісність і версії

- Перевіряйте `Version` перед викликом нових методів або обгортайте виклик у `Попытка`.
- У межах 0.x випуски досі лише додавали методи, поля й події та не змінювали наявні назви й параметри. Зміни поведінки перелічено в [розділі 13](#13-історія-контракту).
- Ігноруйте невідомі події, коди та поля.
- Функції, що спираються на внутрішню будову вебплагіна (`BeginStartCall`, події `call_*`), **не мають гарантії сумісності**: їх може зламати оновлення плагіна на боці сервісу.

### 12.6. Windows 7 / Windows Server 2008 R2

**Випуски 0.9.0 і 0.9.1 не містять бінарних файлів для Windows 7.** Їх можна зібрати самостійно з вихідного коду (цілі `*-win7-windows-msvc`, x86 і x64, див. [build.md](build.md)). Звичайні DLL на Windows 7 не запускаються: вони імпортують функції Windows 8+. Windows Server 2008 без R2 (NT 6.0) не підтримується.

| Варіант збірки Windows 7 | WebView2 |
|---|---|
| `EasyBusyChat.dll` | Встановлюється окремо |
| `EasyBusyChat-WebView2.dll` | Вбудований 109.0.1518.140 |

WebView2 109 — остання версія для Windows 7 / Server 2008 R2; Microsoft не випускає для неї оновлень безпеки з жовтня 2023 року.

Вимоги:

1. Для DLL без вбудованого WebView2 — WebView2 Runtime 109 у вигляді папки з `msedgewebview2.exe` і змінна середовища `WEBVIEW2_BROWSER_EXECUTABLE_FOLDER` з шляхом до неї.
2. TLS 1.2 у WinHTTP: оновлення KB3140245 і `DefaultSecureProtocols` (0xA00) у `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Internet Settings\WinHttp` (і `WOW6432Node`).
3. Проксі на Windows 7 береться з налаштувань IE поточного користувача.

**Вбудований WebView2** розпаковується під час першого відкриття в `%LOCALAPPDATA%\EasyBusyChat\webview2\…`: потрібно близько 550 МБ на кожного користувача Windows, перший запуск довший (тайм-аут відкриття відраховується після розпакування). `Close` і `CancelOperation` зупиняють розпакування; нестача місця — `ui_extract_failed`. Порядок вибору WebView2: `WEBVIEW2_BROWSER_EXECUTABLE_FOLDER` → політика `BrowserExecutableFolder` → встановлений 109 або новіший → вбудований.

## 13. Історія контракту

| Версія | Зміни |
|---|---|
| 0.6.5 | Канонізація `provider`; міжнародний формат телефону; необов'язковий `contactName` |
| 0.6.6 | `SetWebPluginSettings` |
| 0.7.0 | Довільні дії меню (невідомі поля відхиляються), динамічні дії, `SetAccessToken`, `auth_error`, `authMode` (типово `memory`), вебхуки |
| 0.7.1 | `GetUnreadCounts`, `SetDraft`, `chat_closed`, `plugin_load_error`, `unread_changed`; порожній HTTP 200 = `api_unauthorized` |
| 0.8.0 | Метадані, призначення, теги, користувачі, прочитання, refresh-токен, `token_refreshed`, TikTok |
| 0.8.1 | Рядки без `Символ(0)`; уточнені ліміти; захист каналу; окрема збірка Windows 7 |
| 0.8.2–0.8.3 | CSP вікна; `pluginUrl`, `cspSources`; діалог збереження файлів |
| 0.8.4 | `Navigate` чекає готовності сторінки |
| 0.8.6 | Signal; дзвінки у вікні, `calls_changed`, `microphone_unavailable` |
| 0.9.0 | `BeginStartCall`; події `call_incoming`, `call_offer_closed`, `call_outgoing`, `call_answered`, `call_connected`, `call_ended`, `call_recording`, `call_summary`, `call_confirmation_closed`; без готових бінарних файлів Windows 7 |
| 0.9.1 | Піктограма в області сповіщень із лічильником непрочитаних чатів і позначка на кнопці панелі завдань; хрестик вікна ховає його (`Подключено` лишається `Істина`); методи й події без змін |
