# Складання та перевірки

Усі команди нижче виконуються з кореня цього репозиторію. Потрібні Windows, PowerShell, Python 3.11+, Node.js, Rust MSVC та Visual Studio C++ Build Tools із Windows SDK. Поточні джерела використовували Rust 1.97.1 і Node.js 24; `component/Cargo.lock` фіксує залежності. Для CFE потрібні ліцензована платформа 1С / BAS і CF або XML-джерела відповідної базової конфігурації.

## Автономні перевірки

```powershell
python -m unittest discover -s tests -p 'test_*.py'
node component/scripts/check-release-defaults.cjs
node component/scripts/check-win7-imports.cjs --self-test
node component/scripts/test-web-plugin-settings.cjs
node component/scripts/test-chat-actions-0.7.cjs
node component/scripts/test-page-0.7.1.cjs
node component/scripts/test-page-0.8.0.cjs
node component/scripts/test-page-0.8.1.cjs
node component/scripts/test-page-0.8.3.cjs
node component/scripts/test-page-0.8.6.cjs
node tests/frontend-repro.cjs
./tests/run-pipe-repro.ps1
```

`check-release-defaults.cjs` перевіряє стандартні параметри поставки, зокрема таблицю дозволів і заборон CSP. `test-*.cjs` перевіряють сторінку UI (`ui/frontend/index.html`) без запуску WebView2. XML/PE-перевірки не замінюють перевірку застосовності платформи. Frontend harness використовує синтетичні дані і не викликає зовнішній сервіс; pipe harness перевіряє локальний Windows IPC.

Для Rust запускайте Cargo саме з `component`, щоб він прочитав `.cargo/config.toml` зі статичним CRT:

```powershell
Set-Location component
$env:EASYBUSYCHAT_SKIP_UI_BUILD = '1'
cargo test --workspace --locked
cargo fmt --all --check
cargo build --locked --package easy_busy_chat_addin
node scripts/test-build-guards.cjs
./scripts/test-dll-smoke.ps1 -Dll target/debug/EasyBusyChat.dll
Remove-Item Env:EASYBUSYCHAT_SKIP_UI_BUILD
Set-Location ..
```

`EASYBUSYCHAT_SKIP_UI_BUILD=1` дозволений лише у debug/test; така DLL містить заглушку UI та не призначена для поставки. `CARGO_TARGET_DIR` можна спрямувати на окремий локальний кеш. Build guards і DLL smoke враховують його.

## DLL x64 / x86

```powershell
rustup target add x86_64-pc-windows-msvc i686-pc-windows-msvc
./component/scripts/build-release.ps1 -Target x86_64-pc-windows-msvc
./component/scripts/build-release.ps1 -Target i686-pc-windows-msvc
```

Результат: `component/target/<target>/release/EasyBusyChat.dll`. UI збирається в `component/target/ui_target/<target>/release/EasyBusyUI.exe` та вбудовується в DLL. `-OutputRoot <каталог>` змінює корінь `target`. Скрипт перевіряє PE-архітектуру і незмінність SHA-256 UI.

Для перевірки готової DLL: `./component/scripts/test-dll-smoke.ps1 -Target <target> -Dll <DLL> -ExpectedVersion 0.8.6 [-ExpectedUI <EXE>]`. Smoke виконує 20 циклів LoadLibrary/FreeLibrary, перевіряє методи та їхню арність, `Version` і, за потреби, байти вбудованого UI.

## DLL для Windows 7 / Windows Server 2008 R2

Цілі `x86_64-win7-windows-msvc` і `i686-win7-windows-msvc` — tier 3: стандартна бібліотека збирається з джерел на закріпленому nightly.

```powershell
rustup toolchain install nightly-2026-11-20 --profile minimal --component rust-src
./component/scripts/build-release.ps1 -Target x86_64-win7-windows-msvc
./component/scripts/build-release.ps1 -Target i686-win7-windows-msvc
```

Скрипт робить локальну копію залежності `ctor` з виправленою умовою цілі та окремий lockfile у `target/win7`; основний `Cargo.lock` не змінюється, а склад пакетів звіряється з ним після збірки. `check-win7-imports.cjs` перевіряє, що UI і DLL не імпортують функції Windows 8+. Єдиний виняток — відкладений імпорт `advapi32!EventSetInformation`, для якого на Windows 7 підставляється заглушка. Вимоги до Windows 7 (WebView2 109, TLS 1.2 у WinHTTP, проксі) — у [component-api.md](component-api.md#126-windows-7--windows-server-2008-r2).

### DLL з вбудованим WebView2 109

```powershell
./component/scripts/build-release.ps1 -Target x86_64-win7-windows-msvc -WebView2Runtime <runtime x64>
./component/scripts/build-release.ps1 -Target i686-win7-windows-msvc -WebView2Runtime <runtime x86>
```

Поруч зі звичайною `EasyBusyChat.dll` з'являється `EasyBusyChat-WebView2.dll` — та сама DLL, до якої дописано стиснутий runtime. `-WebView2Runtime` приймає папку з `msedgewebview2.exe`, Fixed Version `.cab` або автономний інсталятор 109 з каталогу Microsoft Update («Microsoft Edge-WebView2 Runtime Version 109 Update», збірка 109.0.1518.140); інсталятор лише розпаковується, для цього потрібні Python 3.11+ і `tar.exe` Windows 10/11. Скрипт перевіряє підпис Microsoft, архітектуру та версію 109. Стиснення триває до 15 хвилин. До вже готової DLL runtime додає `scripts/embed-webview2-runtime.ps1`.

Runtime у репозиторії немає. Перед розповсюдженням DLL з ним перевірте [умови Microsoft](https://developer.microsoft.com/microsoft-edge/api/eula/webview2) — див. [THIRD_PARTY.md](../THIRD_PARTY.md).

 `-SigningThumbprint <thumbprint>` вмикає підпис UI перед вбудовуванням, потім підпис DLL; потрібен `signtool`. Без цього параметра результат непідписаний.

Стандартні параметри: статичний CRT, origin `https://tauri.localhost`, iframe analytics/YouTube та DevTools. Не перевизначайте `RUSTFLAGS`/`CARGO_ENCODED_RUSTFLAGS` для стандартної поставки.

Перед CFE-складанням покладіть перевірені DLL у `CommonTemplates/EasyBusyChat_x32/Ext/Template.bin` та `EasyBusyChat_x64/Ext/Template.bin` **обох** розширень. Перевірте хеші та відповідність розрядності. Не замінюйте незалежний макет `EBC_SpreadSheet`.

## CFE у тимчасових базах

Задайте `$platform` шляхом до свого `1cv8.exe`, `$baseConfig` — до CF цільової BAS. Скрипт працює тільки з окремими базами у `.local/release-build`; не передавайте робочу інформаційну базу.

```powershell
python tools/build_releases.py prepare --platform $platform --base-config $baseConfig
python tools/build_releases.py check --platform $platform
python tools/build_releases.py release --platform $platform
```

Замість `--base-config` можна використати `--base-sources <XML-directory>`. `--only EasyBusyChat` або `--only EasyBusyChatUniversal` обирає один варіант. Для іншої базової конфігурації використовуйте окрему робочу копію репозиторію з власною `.local/`.

`check` запускає `CheckConfig` та `CheckCanApplyConfigurationExtensions`. `release` перевіряє незмінність джерел після `check`, збирає CFE, повторно завантажує його і звіряє BSL та бінарні макети. Результати: `.local/releases/*.cfe`; журнали й маніфести: `.local/release-build/`. Інший файл з тим самим іменем релізу не перезаписується автоматично.

До публікації потрібні перевірка у реальному BAS/WebView2 і маніфест версій/архітектур/SHA-256. CI перевіряє автономні тести, але не має ліцензованих BAS-баз і не публікує релізи.
