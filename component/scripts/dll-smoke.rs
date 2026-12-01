// Standalone Windows ABI smoke test. No host callbacks, UI or network requests.
use std::ffi::{c_char, c_void};
use std::path::Path;
use std::ptr::null_mut;

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(path: *const u16) -> *mut c_void;
    fn FreeLibrary(module: *mut c_void) -> i32;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    fn FindResourceW(module: *mut c_void, name: *const u16, kind: *const u16) -> *mut c_void;
    fn LoadResource(module: *mut c_void, resource: *mut c_void) -> *mut c_void;
    fn LockResource(resource: *mut c_void) -> *mut c_void;
    fn SizeofResource(module: *mut c_void, resource: *mut c_void) -> u32;
}

#[repr(C)]
struct InitDoneVTable {
    destructor: usize,
    init: unsafe extern "system" fn(*mut c_void, *const FakeConnection) -> bool,
    memory_manager: unsafe extern "system" fn(*mut c_void, *const FakeManager) -> bool,
    get_info: unsafe extern "system" fn(*mut c_void) -> i32,
    done: unsafe extern "system" fn(*mut c_void),
}

#[repr(C)]
struct FakeManager {
    vtable: &'static FakeMemoryVTable,
}
#[repr(C)]
struct FakeMemoryVTable {
    destructor: usize,
    alloc: unsafe extern "system" fn(*const FakeManager, *mut *mut c_void, u32) -> bool,
    free: unsafe extern "system" fn(*const FakeManager, *mut *mut c_void),
}
#[link(name = "kernel32")]
extern "system" {
    fn GetProcessHeap() -> *mut c_void;
    fn HeapAlloc(heap: *mut c_void, flags: u32, size: usize) -> *mut c_void;
    fn HeapFree(heap: *mut c_void, flags: u32, ptr: *mut c_void) -> i32;
}
unsafe extern "system" fn allocate(
    _: *const FakeManager,
    out: *mut *mut c_void,
    size: u32,
) -> bool {
    *out = HeapAlloc(GetProcessHeap(), 8, size as usize);
    !(*out).is_null()
}
unsafe extern "system" fn free(_: *const FakeManager, ptr: *mut *mut c_void) {
    if !(*ptr).is_null() {
        assert_ne!(HeapFree(GetProcessHeap(), 0, *ptr), 0);
        *ptr = null_mut();
    }
}
static MEMORY_TABLE: FakeMemoryVTable = FakeMemoryVTable {
    destructor: 0,
    alloc: allocate,
    free,
};
static MEMORY: FakeManager = FakeManager {
    vtable: &MEMORY_TABLE,
};
#[repr(C)]
union NativeValue {
    text: NativeString,
    date: [i32; 9],
    number: f64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct NativeString {
    ptr: *mut u16,
    len: u32,
}
#[repr(C)]
struct NativeVariant {
    value: NativeValue,
    elements: u32,
    kind: u16,
}
impl NativeVariant {
    fn empty() -> Self {
        Self {
            value: NativeValue { date: [0; 9] },
            elements: 0,
            kind: 0,
        }
    }
}
#[repr(C)]
struct LanguageVTable {
    destructor: usize,
    register: usize,
    get_props: usize,
    find_prop: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    get_prop_name: usize,
    get_prop: unsafe extern "system" fn(*mut c_void, i32, *mut NativeVariant) -> bool,
    set_prop: usize,
    readable: usize,
    writable: usize,
    get_methods: unsafe extern "system" fn(*mut c_void) -> i32,
    find_method: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
    get_method_name: usize,
    get_params: unsafe extern "system" fn(*mut c_void, i32) -> i32,
    get_default: unsafe extern "system" fn(*mut c_void, i32, i32, *mut NativeVariant) -> bool,
    has_return: unsafe extern "system" fn(*mut c_void, i32) -> bool,
    call_proc: unsafe extern "system" fn(*mut c_void, i32, *mut NativeVariant, i32) -> bool,
    call_func: unsafe extern "system" fn(
        *mut c_void,
        i32,
        *mut NativeVariant,
        *mut NativeVariant,
        i32,
    ) -> bool,
}
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

#[repr(C)]
struct FakeConnection {
    vtable: &'static ConnectionTable,
}
#[repr(C)]
struct ConnectionTable {
    destructor: usize,
    add_error: usize,
    read: usize,
    write: usize,
    register: usize,
    set_buffer: unsafe extern "system" fn(*const FakeConnection, i32) -> bool,
    get_buffer: usize,
    external: unsafe extern "system" fn(
        *const FakeConnection,
        *const u16,
        *const u16,
        *const u16,
    ) -> bool,
    clear: usize,
    set_status: usize,
    reset_status: usize,
}
static PUSH_FAILURE_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
unsafe fn wide_text(mut ptr: *const u16) -> String {
    let mut chars = Vec::new();
    while *ptr != 0 {
        chars.push(*ptr);
        ptr = ptr.add(1);
    }
    String::from_utf16_lossy(&chars)
}
unsafe extern "system" fn set_buffer(_: *const FakeConnection, _: i32) -> bool {
    true
}
unsafe extern "system" fn host_event(
    _: *const FakeConnection,
    _: *const u16,
    name: *const u16,
    payload: *const u16,
) -> bool {
    if wide_text(name) == "operation" {
        let payload = wide_text(payload);
        if payload.contains("invalid_chat_type") && payload.contains("\"state\":\"failed\"") {
            PUSH_FAILURE_SEEN.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    true
}
static CONNECTION_TABLE: ConnectionTable = ConnectionTable {
    destructor: 0,
    add_error: 0,
    read: 0,
    write: 0,
    register: 0,
    set_buffer,
    get_buffer: 0,
    external: host_event,
    clear: 0,
    set_status: 0,
    reset_status: 0,
};
static CONNECTION: FakeConnection = FakeConnection {
    vtable: &CONNECTION_TABLE,
};
unsafe fn string_argument(text: &str) -> NativeVariant {
    let data = wide(text);
    let ptr = HeapAlloc(GetProcessHeap(), 8, data.len() * 2).cast::<u16>();
    assert!(!ptr.is_null());
    std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
    let mut v = NativeVariant::empty();
    v.kind = 22;
    v.value.text = NativeString {
        ptr,
        len: (data.len() - 1) as u32,
    };
    v
}
// Returned strings must report the exact length (no trailing NUL inside wstrLen)
// and still be NUL-terminated right after the data.
unsafe fn variant_text(v: &NativeVariant) -> String {
    assert_eq!(v.kind, 22, "expected a string value");
    let data = v.value.text;
    assert!(!data.ptr.is_null());
    let chars = std::slice::from_raw_parts(data.ptr, data.len as usize);
    assert!(
        !chars.contains(&0),
        "string value contains NUL inside its length"
    );
    assert_eq!(
        *data.ptr.add(data.len as usize),
        0,
        "string value is not terminated"
    );
    String::from_utf16_lossy(chars)
}
unsafe fn discard(v: &mut NativeVariant) {
    if v.kind == 22 {
        let mut p = v.value.text.ptr.cast();
        free(&MEMORY, &mut p);
    }
    *v = NativeVariant::empty();
}
unsafe fn check_push_error(component: *mut c_void) {
    let init = &**(component as *const *const InitDoneVTable);
    assert!((init.init)(component, &CONNECTION));
    let language = component.cast::<usize>().add(1).cast::<c_void>();
    let table = &**(language as *const *const LanguageVTable);
    let mut args = [
        string_argument("https://api.easy-busy.cloud"),
        string_argument("smoke-company"),
        string_argument("synthetic-token"),
    ];
    let mut ret = NativeVariant::empty();
    let method = (table.find_method)(language, wide("Init").as_ptr());
    assert!((table.call_func)(
        language,
        method,
        &mut ret,
        args.as_mut_ptr(),
        3
    ));
    for arg in &mut args {
        discard(arg);
    }
    let mut enabled = NativeVariant::empty();
    enabled.kind = 11;
    enabled.value.date[0] = 1;
    let method = (table.find_method)(language, wide("SetPushEventsEnabled").as_ptr());
    assert!((table.call_proc)(language, method, &mut enabled, 1));
    let mut args = [
        string_argument("Telegram"),
        string_argument("smoke-account"),
        string_argument("380671859543"),
        string_argument("Audit Contact"),
        NativeVariant::empty(),
    ];
    args[4].kind = 3;
    args[4].value.date[0] = 2;
    let method = (table.find_method)(language, wide("BeginOpenChatByIdentity").as_ptr());
    let mut ret = NativeVariant::empty();
    assert!((table.call_func)(
        language,
        method,
        &mut ret,
        args.as_mut_ptr(),
        5
    ));
    for arg in &mut args {
        discard(arg);
    }
    let id = variant_text(&ret);
    assert!(!id.is_empty());
    discard(&mut ret);
    let method = (table.find_method)(language, wide("GetOperationStatus").as_ptr());
    let mut arg = string_argument(&id);
    assert!((table.call_func)(language, method, &mut ret, &mut arg, 1));
    let status = variant_text(&ret);
    assert!(status.contains("invalid_chat_type") && status.contains("\"state\":\"failed\""));
    discard(&mut arg);
    discard(&mut ret);
    let start = std::time::Instant::now();
    while !PUSH_FAILURE_SEEN.load(std::sync::atomic::Ordering::Acquire)
        && start.elapsed() < std::time::Duration::from_secs(3)
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        PUSH_FAILURE_SEEN.load(std::sync::atomic::Ordering::Acquire),
        "local failure not delivered through ExternalEvent"
    );
    println!("PASS: local failure via real DLL GetOperationStatus and fake-host ExternalEvent; no UI/API/message calls");
}

unsafe fn check_api(component: *mut c_void, expected_version: Option<&str>) {
    let init = &**(component as *const *const InitDoneVTable);
    assert!((init.memory_manager)(component, &MEMORY));
    let language = component.cast::<usize>().add(1).cast::<c_void>();
    let table = &**(language as *const *const LanguageVTable);
    for (name, count) in [
        ("Init", 3),
        ("BeginOpen", 0),
        ("BeginOpenChat", 3),
        ("BeginEnsureContact", 4),
        ("BeginOpenChatByIdentity", 5),
        ("GetOperationStatus", 1),
        ("GetLastEvent", 0),
        ("CancelOperation", 1),
        ("SetPushEventsEnabled", 1),
        ("SetWebPluginSettings", 1),
        ("УстановитьНастройкиВебПлагина", 1),
        ("MuteNotifications", 1),
        ("SetChatMenuActions", 1),
        ("SetAccessToken", 1),
        ("УстановитьТокенДоступа", 1),
        ("BeginSetAccessToken", 1),
        ("НачатьУстановкуТокенаДоступа", 1),
        ("GetWebhook", 1),
        ("ПолучитьВебхук", 1),
        ("BeginGetWebhook", 1),
        ("НачатьПолучениеВебхука", 1),
        ("SetWebhook", 3),
        ("УстановитьВебхук", 3),
        ("BeginSetWebhook", 3),
        ("НачатьУстановкуВебхука", 3),
        ("DeleteWebhook", 1),
        ("УдалитьВебхук", 1),
        ("BeginDeleteWebhook", 1),
        ("НачатьУдалениеВебхука", 1),
        ("GetUnreadCounts", 0),
        ("ПолучитьКоличествоНепрочитанных", 0),
        ("BeginGetUnreadCounts", 0),
        ("НачатьПолучениеКоличестваНепрочитанных", 0),
        ("SetDraft", 4),
        ("УстановитьЧерновик", 4),
        ("BeginSetDraft", 4),
        ("НачатьУстановкуЧерновика", 4),
        ("GetChatMetadata", 3),
        ("ПолучитьМетаданныеЧата", 3),
        ("BeginGetChatMetadata", 3),
        ("НачатьПолучениеМетаданныхЧата", 3),
        ("SetChatMetadata", 4),
        ("УстановитьМетаданныеЧата", 4),
        ("BeginSetChatMetadata", 4),
        ("НачатьУстановкуМетаданныхЧата", 4),
        ("AssignChat", 4),
        ("НазначитьЧат", 4),
        ("BeginAssignChat", 4),
        ("НачатьНазначениеЧата", 4),
        ("UnassignChat", 4),
        ("СнятьНазначениеЧата", 4),
        ("BeginUnassignChat", 4),
        ("НачатьСнятиеНазначенияЧата", 4),
        ("GetChatAssignment", 3),
        ("ПолучитьНазначениеЧата", 3),
        ("BeginGetChatAssignment", 3),
        ("НачатьПолучениеНазначенияЧата", 3),
        ("AddChatTag", 5),
        ("ДобавитьТегЧата", 5),
        ("BeginAddChatTag", 5),
        ("НачатьДобавлениеТегаЧата", 5),
        ("RemoveChatTag", 4),
        ("УдалитьТегЧата", 4),
        ("BeginRemoveChatTag", 4),
        ("НачатьУдалениеТегаЧата", 4),
        ("GetTags", 1),
        ("ПолучитьТеги", 1),
        ("BeginGetTags", 1),
        ("НачатьПолучениеТегов", 1),
        ("GetCompanyUsers", 1),
        ("ПолучитьПользователейКомпании", 1),
        ("BeginGetCompanyUsers", 1),
        ("НачатьПолучениеПользователейКомпании", 1),
        ("MarkChatRead", 3),
        ("ОтметитьЧатПрочитанным", 3),
        ("BeginMarkChatRead", 3),
        ("НачатьОтметкуЧатаПрочитанным", 3),
        ("RefreshAccessToken", 0),
        ("ОбновитьТокенДоступа", 0),
        ("BeginRefreshAccessToken", 0),
        ("НачатьОбновлениеТокенаДоступа", 0),
        ("SetRefreshToken", 2),
        ("УстановитьТокенОбновления", 2),
        ("Ping", 0),
    ] {
        let id = (table.find_method)(language, wide(name).as_ptr());
        assert!(id >= 0, "missing method {name}");
        assert_eq!(
            (table.get_params)(language, id),
            count,
            "changed arity {name}"
        );
    }
    // Optional webhook arguments: accountId of Get/Delete and bearerToken of Set default to "".
    for (name, param, has_default) in [
        ("GetWebhook", 0, true),
        ("BeginGetWebhook", 0, true),
        ("DeleteWebhook", 0, true),
        ("BeginDeleteWebhook", 0, true),
        ("SetWebhook", 0, false),
        ("SetWebhook", 1, false),
        ("SetWebhook", 2, true),
        ("BeginSetWebhook", 2, true),
        ("SetAccessToken", 0, false),
    ] {
        let id = (table.find_method)(language, wide(name).as_ptr());
        let mut value = NativeVariant::empty();
        assert_eq!(
            (table.get_default)(language, id, param, &mut value),
            has_default,
            "default of {name} parameter {param}"
        );
        discard(&mut value);
    }
    // 0.7.1: every unread-count/draft method returns a value (Boolean or operation id String).
    for name in [
        "GetUnreadCounts",
        "ПолучитьКоличествоНепрочитанных",
        "BeginGetUnreadCounts",
        "НачатьПолучениеКоличестваНепрочитанных",
        "SetDraft",
        "УстановитьЧерновик",
        "BeginSetDraft",
        "НачатьУстановкуЧерновика",
        "GetWebhook",
        "BeginSetWebhook",
    ] {
        let id = (table.find_method)(language, wide(name).as_ptr());
        assert!(
            (table.has_return)(language, id),
            "{name} must return a value"
        );
    }
    // SetDraft has no optional parameters: an empty text must be passed explicitly to clear.
    for name in ["SetDraft", "BeginSetDraft"] {
        let id = (table.find_method)(language, wide(name).as_ptr());
        for param in 0..4 {
            let mut value = NativeVariant::empty();
            assert!(
                !(table.get_default)(language, id, param, &mut value),
                "{name} parameter {param} must not have a default"
            );
            discard(&mut value);
        }
    }
    // 0.8.0 methods: every one returns a value; only AddChatTag.color and the query of
    // GetTags/GetCompanyUsers are optional (default ""). userIds has no default.
    for (names, count, optional) in [
        (
            [
                "GetChatMetadata",
                "ПолучитьМетаданныеЧата",
                "BeginGetChatMetadata",
                "НачатьПолучениеМетаданныхЧата",
            ],
            3,
            &[][..],
        ),
        (
            [
                "SetChatMetadata",
                "УстановитьМетаданныеЧата",
                "BeginSetChatMetadata",
                "НачатьУстановкуМетаданныхЧата",
            ],
            4,
            &[][..],
        ),
        (
            [
                "AssignChat",
                "НазначитьЧат",
                "BeginAssignChat",
                "НачатьНазначениеЧата",
            ],
            4,
            &[][..],
        ),
        (
            [
                "UnassignChat",
                "СнятьНазначениеЧата",
                "BeginUnassignChat",
                "НачатьСнятиеНазначенияЧата",
            ],
            4,
            &[][..],
        ),
        (
            [
                "GetChatAssignment",
                "ПолучитьНазначениеЧата",
                "BeginGetChatAssignment",
                "НачатьПолучениеНазначенияЧата",
            ],
            3,
            &[][..],
        ),
        (
            [
                "AddChatTag",
                "ДобавитьТегЧата",
                "BeginAddChatTag",
                "НачатьДобавлениеТегаЧата",
            ],
            5,
            &[4][..],
        ),
        (
            [
                "RemoveChatTag",
                "УдалитьТегЧата",
                "BeginRemoveChatTag",
                "НачатьУдалениеТегаЧата",
            ],
            4,
            &[][..],
        ),
        (
            [
                "GetTags",
                "ПолучитьТеги",
                "BeginGetTags",
                "НачатьПолучениеТегов",
            ],
            1,
            &[0][..],
        ),
        (
            [
                "GetCompanyUsers",
                "ПолучитьПользователейКомпании",
                "BeginGetCompanyUsers",
                "НачатьПолучениеПользователейКомпании",
            ],
            1,
            &[0][..],
        ),
        (
            [
                "MarkChatRead",
                "ОтметитьЧатПрочитанным",
                "BeginMarkChatRead",
                "НачатьОтметкуЧатаПрочитанным",
            ],
            3,
            &[][..],
        ),
        (
            [
                "RefreshAccessToken",
                "ОбновитьТокенДоступа",
                "BeginRefreshAccessToken",
                "НачатьОбновлениеТокенаДоступа",
            ],
            0,
            &[][..],
        ),
        (
            [
                "SetRefreshToken",
                "УстановитьТокенОбновления",
                "SetRefreshToken",
                "SetRefreshToken",
            ],
            2,
            &[][..],
        ),
    ] {
        for name in names {
            let id = (table.find_method)(language, wide(name).as_ptr());
            assert!(id >= 0, "missing method {name}");
            assert!(
                (table.has_return)(language, id),
                "{name} must return a value"
            );
            for param in 0..count {
                let mut value = NativeVariant::empty();
                assert_eq!(
                    (table.get_default)(language, id, param, &mut value),
                    optional.contains(&param),
                    "default of {name} parameter {param}"
                );
                discard(&mut value);
            }
        }
    }
    let version_id = (table.find_prop)(language, wide("Version").as_ptr());
    assert!(version_id >= 0);
    let mut value = NativeVariant::empty();
    assert!((table.get_prop)(language, version_id, &mut value));
    let version = variant_text(&value);
    if let Some(expected) = expected_version {
        assert_eq!(version, expected);
    }
    discard(&mut value);
    let ping = (table.find_method)(language, wide("Ping").as_ptr());
    let mut ret = NativeVariant::empty();
    assert!((table.call_func)(language, ping, &mut ret, null_mut(), 0));
    assert_eq!(
        ret.value.text.len, 4,
        "Ping must return exactly 4 UTF-16 units"
    );
    assert_eq!(variant_text(&ret), "pong");
    discard(&mut ret);
    assert!(!(table.call_func)(
        language,
        ping,
        &mut NativeVariant::empty(),
        null_mut(),
        -1
    ));
    println!("PASS: Native API methods/arity, Version={version}, Ping with null argument array");
}

fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    let path = Path::new(arguments.get(1).expect("DLL path required"))
        .canonicalize()
        .unwrap();
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect();
    for cycle in 0..20 {
        unsafe {
            let module = LoadLibraryW(wide.as_ptr());
            assert!(
                !module.is_null(),
                "DLL load failed: {}",
                std::io::Error::last_os_error()
            );
            let names = GetProcAddress(module, c"GetClassNames".as_ptr());
            let create = GetProcAddress(module, c"GetClassObject".as_ptr());
            let destroy = GetProcAddress(module, c"DestroyObject".as_ptr());
            assert!(!names.is_null() && !create.is_null() && !destroy.is_null());
            let names: unsafe extern "C" fn() -> *const u16 = std::mem::transmute(names);
            let create: unsafe extern "C" fn(*const u16, *mut *mut c_void) -> i32 =
                std::mem::transmute(create);
            let destroy: unsafe extern "C" fn(*mut *mut c_void) -> i32 =
                std::mem::transmute(destroy);
            let mut first = null_mut();
            let mut second = null_mut();
            assert_eq!(create(names(), &mut first), 1);
            assert_eq!(create(names(), &mut second), 1);
            assert!(!first.is_null() && !second.is_null() && first != second);
            if cycle == 0 {
                check_api(first, arguments.get(3).map(String::as_str));
                check_push_error(first);
            }
            let table = &**(first as *const *const InitDoneVTable);
            (table.done)(first);
            (table.done)(first); // Done must be idempotent.
            assert_eq!(destroy(&mut first), 0);
            assert_eq!(destroy(&mut second), 0); // Drop must also stop worker without Done.
            assert!(first.is_null() && second.is_null());
            if let Some(exe) = arguments
                .get(2)
                .filter(|value| cycle == 0 && !value.is_empty())
            {
                let expected = std::fs::read(exe).unwrap();
                let resource = FindResourceW(module, 101 as *const u16, 10 as *const u16);
                assert!(!resource.is_null());
                let size = SizeofResource(module, resource) as usize;
                let data = LockResource(LoadResource(module, resource));
                assert!(!data.is_null());
                assert!(
                    std::slice::from_raw_parts(data as *const u8, size) == expected,
                    "Embedded UI differs from supplied artifact"
                );
            }
            assert_ne!(FreeLibrary(module), 0);
        }
    }
    println!("PASS: 20 DLL load/unload cycles, 40 component instances, Done and Drop");
}
