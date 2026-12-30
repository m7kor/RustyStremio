# تقرير تدقيق أمني وهندسي شامل

**المشروعان:**
1. `m7kor/stremio-native-enhanced` — المستودع المحلي `D:\Project\Snative` (فرع `enhanced-main`، HEAD `6cc2d75`، رخصة GPL-3.0).
2. `m7kor/stream-server` — النسخة المثبتة في `Cargo.toml` عند الإصدار `42d87f4a64332374bad62b09d4da601cdf635e82` (رخصة MIT).

**نطاق التدقيق:** مراجعة ساكنة (Static Review) للكود المصدري، ملفات البناء، سير عمل CI، الاعتماديات، وحدود الثقة بين العميل والخادم المدمج.

**حالة التنفيذ:** نُفِّذت الإصلاحات الهندسية والأمنية على نسخة العمل الحالية (فرع `enhanced-main`، دون commit) للعميل والخادم المورّد في `vendor/stream-server`؛ تفاصيل كل إصلاح وحالة التحقق والمخاطر المتبقية في القسم 8.

**حدود التحقق:**
- `cargo audit` / `cargo deny` غير مثبتين محليًا؛ أُضيف فحص `cargo audit` إلزامي و`cargo deny` إلى CI ولم يُشغَّلا محليًا.
- تم التحقق محليًا من ترجمة الخادم والعميل واختبارات مختارة؛ التفاصيل في القسم 8.4.
- التوقيع التشفيري لتحديثات العميل/الخادم غير منفَّذ لعدم توفر مفاتيح/بنية إصدار موقّعة؛ ما زال التحقق يعتمد على SHA-256 من نفس مصدر الإصدار (قسم 8.5).
- التدقيق ليس اختبار اختراق؛ بعض النتائج موسومة بـ «يحتاج تحقق» حيث تتطلب إثباتًا عمليًا.

---

## 1. الملخص التنفيذي

المشروعان ناضجان نسبيًا مقارنة بمشروع مكتبي نموذجي: توجد طبقة أمان في الخادم (SSRF guard، تحقق SHA-256، CSRF، توكن)، وتشفير نسخ احتياطي بمفتاح مشتق من كلمة مرور (Argon2 + XChaCha20-Poly1305)، وعزل Lua، واختبارات (~308 في العميل و~132 في الخادم)، و26 commit تحسين فوق المنبع.

لكن التدقيق كشف **مجموعة مشاكل حقيقية**، أهمها:

| # | الخطورة | المشكلة | المكوّن |
|---|---------|---------|---------|
| C1 | حرجة | بوابات الخادم المدمج (in-process) تتجاوز التوكن بالكامل؛ وبالمقابل إذا ضُبط `STREMIO_SERVER_AUTH_TOKEN` بيئيًا فستفشل طلبات التطبيق الداخلية بـ401 | `core-env/src/lib.rs` |
| C2 | حرجة | ثغرة CSRF في الخادم: فحص `sec-fetch-site` فقط + السماح بأي Origin على loopback (أي منفذ) + توكن اختياري افتراضيًا + مسارات تغيير حالة عبر GET | `stream-server/src/lib.rs` |
| H1 | عالية | التنزيلات تعلن «مكتملة» دون التحقق من اكتمال البايتات (رد مبتور/مغلق مبكرًا) | `app/src/downloads.rs` |
| H2 | عالية | تحديثات العميل والخادم تُحمَّل من GitHub مع checksum من نفس المصدر بلا توقيع؛ حدود حجم/مهلة غير كافية | `app/src/updater.rs`, `stream-server/updater/*` |
| H3 | عالية | إعدادات الخادم: تسجيل كلمة مرور بروكسي التورنت بنص صريح في اللوج (debug) وتخزينها نصًا في `settings.json` | `stream-server/routes/system.rs` |
| H4 | عالية | روابط `local-addon` الأرشيفية مبنية بصيغة لا تطابق الموجّه → ميزة معطلة/400، ومعالج الكتالوج يتجاهل `id/extra` | `stream-server/local_addon/mod.rs` |
| H5 | عالية | `panic = "abort"` في release الخاص بخادم standalone يتناقض مع `CatchPanicLayer`، ما يحوّل أي panic في الخادم إلى إنهاء العملية كلها | `stream-server/Cargo.toml`, `lib.rs` |
| M1 | متوسطة | مسارات حساسة غير مشمولة بتوكن/فحص (device-info, opensubHash, subtitles, stats, local-addon, casting player...) | `stream-server/src/lib.rs` |
| M2 | متوسطة | تسجيل روابط تحتوي معلمات موقّعة/بيانات اعتماد في `archive.rs` و`proxy` | `stream-server/routes/archive.rs` |
| M3 | متوسطة | `time` غير مُتحقق في `/casting/transcode` يُمرَّر إلى ffmpeg؛ أوامر ffmpeg بلا `-nostdin` وتُنفَّذ من PATH | `stream-server/routes/casting.rs` |
| M4 | متوسطة | `add_to_path` يستخدم `unsafe { std::env::set_var }` في عملية متعددة الخيوط (سباق بيانات) | `stream-server/ffmpeg_setup.rs` |
| M5 | متوسطة | تنزيلات بلا حدود ذاكرة (`response.bytes()` / `sha256_file` يقرأ الملف كاملًا) → DoS محتمل عند استجابة ضخمة | `stream-server/{ytdlp,ffmpeg_setup,updater}` |
| M6 | متوسطة | إدارة مفاتيح الأسرار: بقاء اعتماد التنزيل في keyring بعد الفشل/الإلغاء، و`DownloadSource` يخزّن الترويسات كاملة | `app/src/downloads.rs` |
| M7 | متوسطة | أسماء ملفات Windows المحجوزة (`CON`, `NUL`, `COM1`...) لا تُرفض → فشل تنزيل/سلوك غير متوقع | `app/src/downloads.rs` |
| M8 | متوسطة | صلاحية مسار/مفتاح جلسات الأرشيف وقابلية الكتابة فوق مفتاح موجود، و`unwrap()` في مسار الطورنت | `stream-server/routes/archive.rs` |
| M9 | متوسطة | أسرار إعدادات/تشفير في الذاكرة لا تُصفَّر دائمًا (كلمة مرور التصدير، محتوى الأسرار المفكوكة) | `app/src/backup.rs`, `secure_settings.rs` |
| M10 | متوسطة | `panic`/`expect`/`unwrap` في مسارات إنتاج (مسارات الطلب في `stream.rs`، وتهيئة `paths.rs`/`localization.rs`/`image_cache.rs`، و`magnet`/الملفات) | العميل والخادم |
| L1 | منخفضة | ازدواجية/ضخامة ملفات (~242KB `mpv_integration.rs`, 2.5k سطر `actor.rs`) و~274 `unsafe` بلا تدقيق FFI كافٍ | العميل |
| L2 | منخفضة | `unsafe` غير موثق بالكامل في واجهات COM/Windows و`wakeup_actor` يعتمد على ترتيب الإلغاء | العميل |
| L3 | منخفضة | CI يغطي Linux فقط في clippy/tests؛ لا اختبارات تكامل طرف-لطرف للخادم المدمج مع التوكن | CI |
| L4 | منخفضة | انحراف عن المنبع (26 commit) مع تغييرات في `Cargo.toml` وأسرار/توكن قد تُصعّب الدمج مستقبلًا | مستودع |

---

## 2. تدقيق الخادم `stream-server` @ `42d87f4`

### 2.1 حرجة

#### C2 — CSRF وغياب إلزامي للتوكن في الوضع المحلي
**الملفات:** `server/src/lib.rs:1028-1196`

- `local_security_guard` يقبل `Origin` إذا كان المضيف loopback **بأي منفذ** (`is_allowed_origin`, ~1049-1061) أو مخطط `stremio`. أي صفحة ويب محلية على `http://127.0.0.1:<أي-منفذ>` يمكنها توجيه طلبات للخادم.
- الفحص الوحيد ضد CSRF هو ترويسة `Sec-Fetch-Site: cross-site`؛ المتصفحات لا ترسلها دائمًا في كل السياقات، والطلبات من نفس الموقع (same-site) بمنافذ مختلفة تُعد same-site وتمر. `stremio://` تُقبل أيضًا كأصل.
- التوكن **اختياري** في وضع standalone (`binary_default` يقرأ `STREMIO_SERVER_AUTH_TOKEN` وإن لم يوجد فالتوكن `None`، ~135-140). عند غياب التوكن تصبح مسارات تغيير الحالة مثل `GET /removeAll`، `GET /{hash}/remove`، `GET /{hash}/create`، `GET /settings` (تعديل الإعدادات عبر GET؟ راجع `routes/system.rs` — التعديل يستخدم POST عادةً، لكن بعض المسارات GET) قابلة للاستدعاء من أي صفحة محلية.
- حتى مع وجود توكن، المسارات غير المدرجة في `is_sensitive_control_path` (انظر M1) لا تتطلب توكنًا.

**الإصلاح:**
1. اجعل التوكن إلزاميًا في standalone (وَلّده تلقائيًا عند أول تشغيل واحفظه بصلاحيات 0600، أو اطبع تحذيرًا وأوقف التشغيل).
2. افحص `Origin`/`Referer` بدقة: اسمح فقط بأصل التطبيق نفسه (منفذ الخادم) أو `stremio://`، وارفض غياب `Origin` للطلبات غير الآمنة من المتصفح (اعتمد على `Sec-Fetch-Site` كإشارة إضافية لا وحيدة).
3. اجعل كل مسارات تغيير الحالة POST/PUT/DELETE (بما فيها `removeAll` و`{hash}/create` و`{hash}/remove`)، أو اشترط توكنًا في كل الحالات.
4. منع طلبات المتصفح عبر `Content-Type: application/json` + فحص preflight.

### 2.2 عالية

#### H3 — تسجيل كلمة مرور بروكسي التورنت بنص صريح
**الملف:** `server/src/routes/system.rs:453`
```rust
tracing::debug!("update_settings: received payload: {:?}", payload);
```
`payload` يحتوي `btProxyPassword` (وكذلك بيانات أخرى محتملة). يُسجَّل في `debug`، وإذا كان مستوى اللوج `debug` أو `trace` مفعّلًا (شائع لاكتشاف المشاكل أو في إعدادات المستخدمين) تظهر كلمة المرور في ملفات اللوج. كما أن `settings.json` يخزّن `bt_proxy_password` نصًا صريحًا.

**الإصلاح:** احذف/اخفِ الحقول الحساسة قبل التسجيل (`redact_settings_payload`)، وفضّل تخزين كلمة المرور في مخزن نظام التشغيل (keyring) أو مشفرة بمفتاح محلي. غيّر مستوى السجل إلى trace مع تنقيح صريح.

#### H4 — روابط أرشيف `local-addon` لا تطابق الموجّه
**الملفات:** `server/src/local_addon/mod.rs` (بناء URL: `/zip/stream?archive=...&file=...`)، `server/src/routes/archive.rs:390-450` (`stream_content_query` يتوقع `Query<StreamParams>` بحقلي `key` و`file`)

- `StreamParams` يتطلب `key`، لكن الـ add-on يرسل `archive` و`file` فقط → 400 (missing query parameter) لكل عنصر أرشيف في المكتبة المحلية.
- معالج الكتالوج (`handle_catalog`) يتجاهل `id` و`extra` ويرجع كل العناصر دائمًا، ما يكسر التصفح/البحث/الترتيب.
- `handle_stream` يمرر `bt:` info hash دون تحقق (`is_valid_info_hash` غير مستخدم هناك).

**الإصلاح:** وحّد عقد الاستعلام (`key` مقابل `archive`)، وأضف اختبار تكامل يبني URL من add-on يمرره إلى الموجّه فعليًا. أضف تحقق info-hash وفلترة `extra`.

#### H5 — `panic = "abort"` يُعطّل `CatchPanicLayer`
**الملفات:** `Cargo.toml:14-18` في مستودع `stream-server` (`[profile.release] panic = "abort"`)، `server/src/lib.rs` (طبقة `CatchPanicLayer` عبر `tower-http`)

`CatchPanicLayer` يعمل فقط مع `panic = "unwind"`. في standalone release مع `abort`، أي panic داخل معالج (مثل `stream.rs:450,453,457,863,866,870` التي تفك `.unwrap()` على تحويل ترويسات/محتوى) يقتل العملية بالكامل ويسقط كل الجلسات. العميل يفرض `panic = "unwind"` في workspace، لكن الخادم standalone يُبنى بـ `abort`.

**الإصلاح:** غيّر إلى `panic = "unwind"`، أو أزل `unwrap` نهائيًا من مسارات الطلب (استخدم قيمًا ثابتة/`HeaderValue::from_static` و`from_str` مع معالجة الخطأ).

#### H2 — سلسلة تحديث غير موقّعة من نفس المصدر
**الملفات:** `server/src/updater/{mod,assets,github,staging,installer}.rs`، والعميل `app/src/updater.rs`

- كلٌّ من الخادم والعميل يجلب قائمة الإصدارات من GitHub ثم يجلب الأصل و`SHA256SUMS` من **نفس الإصدار/المصدر**. التحقق بـ SHA-256 يحمي من التلف فقط، وليس من استبدال الأصل + الـ checksum معًا (مثل اختراق حساب/إصدار GitHub). لا يوجد توقيع Minisign/Ed25519 أو تثبيت مفتاح.
- لا مهلة (timeout) على عميل HTTP في `updater` (`make_client` بلا timeout)، ولا حد لحجم الأصل أثناء التنزيل؛ `sha256_file` يقرأ الملف كاملًا في الذاكرة.
- `download_asset` يتجاهل الحجم المعلن؛ أصل ضخم أو استجابة بطيئة/لا نهائية قد تستهلك الذاكرة/القرص.
- في الخادم: `staging_root.join(format!("v{}", version))` ثم `dir.join(&asset.name)` باسم أصل قادم من GitHub دون تعقيم (`..`/فواصل) — يعتمد على ثقة GitHub، لكن الأفضل التحقق.
- `select_required_assets` يختار أول `.msi` بلا تحقق من المعمارية/الاسم الدقيق.
- التثبيت التلقائي على Windows فقط؛ التحديث على Linux معطّل (سلوك مقصود لكن يجب توثيقه).

**الإصلاح:**
1. أضف توقيعًا (minisign/Ed25519) يُتحقق منه بمفتاح عام مضمّن في التطبيق (أو TUF/تحديث موقّع).
2. أضف مهلة اتصال/قراءة وحدًا أقصى للحجم (مثل 150MB للـ MSI) وفحص `Content-Length` مع قراءة متدفقة وحدّ أقصى.
3. حصّن `asset.name` (اسم ملف فقط، بلا مسارات) واختبر `version` ضد `[A-Za-z0-9._-]`.
4. استخدم hashing متدفق بدل قراءة الملف كاملًا.

### 2.3 متوسطة

#### M1 — تغطية ناقصة لمسارات التحكم الحساسة
**الملف:** `server/src/lib.rs:1063-1090`

`is_sensitive_control_path` يغطي `/settings`, `/removeAll`, `/create`, `/get-https`, `/update*`, `/hlsv2*`, `/probe*`, `/tracks/`, `/yt*`, `/diagnostics*`, `/cache*`, `/proxy*`, `/ftp*`, `/casting/transcode*`, `/casting/convert*`, `/zip|rar|7zip|tar|tgz|nzb*`, `ends_with("/create")`, `ends_with("/remove")`.

غير المغطى (يمر بدون توكن في الوضع المحلي حتى مع تهيئته):
- `GET /device-info`, `/hwaccel-profiler`, `/network-info`, `/stats.json`, `/list` (تسريب معلومات عن الجهاز/الشبكة أو استهلاك موارد).
- `/opensubHash*`, `/subtitlesTracks`, `/{infoHash}/subtitles.*` (تستدعي شبكة خارجية → إساءة استخدام SSRF محدودة).
- `/local-addon/*` (استدعاء مكتبة محلية/إرجاع ملفات `file://`).
- `/casting/{devID}` و`/casting/` (اكتشاف/تحكم بأجهزة العرض)، و`/casting/*/player` (ليس ضمن transcode/convert).
- `/{ipc_key}/downloader/*` (تحكم بمهام التحميل).
- `GET /samples/{filename}` إن وُجد.

**الإصلاح:** اعمل بنموذج allowlist: كل المسارات تتطلب توكنًا إلا قائمة محدودة جدًا للصحة/الحركة (`/heartbeat`). هذا أبسط وأكثر أمانًا من قائمة حظر.

#### M2 — تسجيل روابط تحتوي أسرارًا/معلمات موقّعة
**الملفات:** `server/src/routes/archive.rs:69,127` (`tracing::info!("Downloading archive from URL: {}", parsed)`) و`server/src/routes/archive.rs` في مواضع أخرى

روابط الأرشيف (مثل روابط سحابية موقّعة بمعلمات `sig`/`token`/`X-Amz-*`) تُسجّل كاملة، فتلوث اللوجات. كذلك أخطاء `reqwest` قد تحمل URL (استخدم `without_url()`).

**الإصلاح:** استخدم `sanitized_url_for_log` (موجود في `core-env`) أو أعدّ دالة تنقيح مشتركة في `net_security` تخفي الاستعلام/المستخدم/كلمة المرور.

#### M3 — مدخلات ffmpeg في `/casting/transcode` و`convert`
**الملف:** `server/src/routes/casting.rs`

- `time: Option<f64>` غير مُتحقق (قد يكون `NaN`/`-inf`/سالب ضخم) ويُمرَّر إلى `-ss`. تحقق من `is_finite() && >= 0.0` ووضع حد أعلى.
- سباق/إساءة: كل GET ينشئ عملية ffmpeg جديدة؛ لا حد تزامن واضح (راجع وجود semaphore).
- `Command::new("ffmpeg")` يبحث في PATH؛ ابحث بالمسار المطلق من `ffmpeg_setup` إن أمكن، وأضف `-nostdin` و`-hide_banner`.
- `validate_media_input_url` يسمح بعناوين عامة وعنوان الخادم نفسه؛ جيد، لكن راجع `player_control` (stub `not_implemented`) والتوثيق.

#### M4 — سباق بيانات في `std::env::set_var`
**الملف:** `server/src/ffmpeg_setup.rs` (`add_to_path`)

`unsafe { std::env::set_var("PATH", ...) }` في عملية متعددة الخيوط (tokio) هو UB/سباق بيانات وفق Rust 2024. استخدم مسار ffmpeg صريحًا في كل `Command` بدل تعديل `PATH` العام، أو غيّره قبل بدء الـ runtime فقط.

#### M5 — استهلاك ذاكرة غير محدود عند التنزيل
**الملفات:** `server/src/ytdlp.rs` (تنزيل الثنائي و`SHA256SUMS`)، `server/src/ffmpeg_setup.rs` (`response.bytes()`)، `server/src/updater/*` (`sha256_file`)

- `response.bytes()` يقرأ كل الجسم في الذاكرة؛ استجابة ضخمة (أو خادم مضلّل) قد تستنزف RAM.
- `ytdlp` يتنزّل من GitHub release مع checksum من نفس الإصدار (نفس مشكلة H2).
- أضف مهلة، حد حجم (مثل 256MB للـ ffmpeg، 100MB لـ yt-dlp)، وقراءة متدفقة إلى ملف مع hashing أثناء القراءة.

#### M8 — جلسات الأرشيف والـ NZB
**الملفات:** `server/src/routes/archive.rs` (`create_session_with_key`, `stream_file`)، `server/src/routes/nzb.rs`

- `create_session_with_key` يقبل مفتاحًا من المستدعي ويدرجه في `DashMap` مباشرة؛ مفتاح موجود قد يُستبدل (إبطال/تلويث جلسة قائمة).
- `stream_file` (`archive.rs:436`): `parts[0].strip_prefix("torrent:").unwrap()` محمي بفحص `starts_with`، لكن `hash_part` غير مُتحقق عبر `is_valid_info_hash` قبل استخدامه.
- `resolve_path` في الأرشيف يستخدم `resolve_path` بعد فك `lz` — يُفترض فحص الحجم بعد الفك (bomb). تحقق من وجود حد.
- `nzb.rs`: `NzbServer { host, port, ssl }` — تحقق من `host` (هل يمر عبر `validate_ftp_target`/SSRF؟ NNTP قد يتصل بأي مضيف). تحقق من أن المضيف عام وأن المنفذ ضمن نطاق معقول، وأن `connections` محدودة.

#### M10 — `unwrap` في مسارات الطلب (خادم)
**الملفات:** `server/src/routes/stream.rs:450,453,457,863,866,870`، `server/src/routes/archive.rs:436`، `enginefs/backend/libtorrent/playback.rs:425` (`expect("stable timestamp initialized")`)

المعظم ثوابت (`.parse()` لـ `"bytes"` وقيم MIME ثابتة) لكنه panic في مسار الطلب؛ النتيجة قاتلة خصوصًا مع `panic = "abort"` (H5). استبدلها بـ `HeaderValue::from_static` / `from_str().map_err(...)`.

### 2.4 ملاحظات أخرى (تحتاج تحقق/منخفضة)

- `net_security.rs`: جيد عمومًا (رفض loopback/private/CGNAT/IPv6 mapped، تثبيت DNS، إعادة تحقق عند التحويل، فصل auth عند تغيير الأصل، `read_body_limited`, مقارنة ثابتة الزمن). راجع: `resolve_public_addrs` يرفض إن كان **أي** عنوان محظور (متشدد لكن آمن)، والـ allowlist مطابقة نصية دقيقة للمضيف (تجنب wildcard).
- `routes/proxy.rs`: يمرر ترويسات الطلب (بما فيها `authorization`, `cookie`, `origin`, `referer`) من الاستعلام؛ عند غياب التوكن يصبح وكيلًا عامًا محليًا. بعد إلزام التوكن (C2) تتحسن المخاطرة. راجع ترويسات الاستجابة المخصصة التي تستطيع تجاوز ترويسات الأمان.
- `routes/ftp.rs`: `curl` يستخدم `--proto =ftp,ftps --proto-redir =ftp,ftps --max-time 30` مع `kill_on_drop` والتحقق من IP العام — جيد.
- `routes/subtitles.rs`: **تصحيح نتيجة سابقة:** `text/vtt` للترجمات المدمجة صحيح لأن `enginefs/src/engine.rs` يستخرجها عبر ffmpeg بصيغة `webvtt`؛ ومسار `subtitle_proxy_response` يضبط `text/vtt` لـ VTT و`application/x-subrip` لـ SRT و`text/x-ssa` لـ ASS/SSA. لا توجد مشكلة content-type هنا.
- `routes/youtube.rs`: تحقق من `yt-dlp` timeout/حد الحجم لتنزيل الفيديو/الصوت.
- `routes/system.rs:935` `get_samples` — راجع ما إذا كان يعيد بيانات حقيقية أم stub.
- `state.rs`: `DashMap` للأرشيف/جلسات NZB بلا حد أقصى للعدد (memory leak محتمل عبر إنشاء جلسات متكررة). أضف حدًا/انتهاء صلاحية.
- `local_addon/mod.rs`: `state.local_index.items.read().unwrap()` — `RwLock` مسموم يقتل الطلب (poisoning). استخدم `unwrap_or_else(|e| e.into_inner())` أو `parking_lot`.
- `routes/hls.rs`: يبني روابط بناءً على `base_url` من الطلب/الإعدادات؛ راجع Header Injection إن كان `base_url` قابلًا للتحكم (Host). عادة `AppState.base_url` ثابت.
- 22 موضع `unsafe` في الخادم — معظمها في طبقة FFI لـ libtorrent (autocxx/cxx). راجع حدود `unsafe` وتغليفها.

---

## 3. تدقيق العميل `stremio-native-enhanced`

### 3.1 حرجة/عالية

#### C1 — الخادم المدمج in-process يتجاوز التوكن (وتعطل عند ضبطه بيئيًا)
**الملفات:** `core-env/src/lib.rs:188-226` (`fetch_in_process`)، `core-env/src/lib.rs:500-519` (`in_process_router`)، `app/src/main.rs:463-504`

- `main.rs` يولّد `server_auth_token` عشوائيًا (32 بايت hex) لكل تشغيل ويشغّل الخادم عبر `ServerConfig { auth_token: Some(token) }` ثم `set_embedded_server_auth(&server_url, token)` للاستدعاءات عبر HTTP. هذا جيد للمسار الشبكي المحلي.
- لكن مسار `fetch_in_process` (الميزة `in-process`) يبني موجّهًا بـ `stream_server::build_router(app_state)` الذي يستخدم `SecurityConfig::from_env()` بدل توكن `ServerConfig`. النتيجة:
  1. إذا لم يكن `STREMIO_SERVER_AUTH_TOKEN` مضبوطًا في البيئة → `auth_token = None` → كل الطلبات الداخلية تتجاوز بوابة التوكن نهائيًا (بما فيها المسارات الحساسة). هذا مقبول إن كان in-process لا يخرج عن العملية، لكنه يكسر نموذج الدفاع بالطبقات ويجعل أي مسار in-process قابل للوصول (إن استُدعي من add-on أو plugin أو سلسلة بيانات إدخال) يتجاوز المصادقة.
  2. إذا كان `STREMIO_SERVER_AUTH_TOKEN` مضبوطًا في البيئة (مثلاً من سكربت أو مستخدم) → الخادم المدمج (`from_server_config`؟ راجع: `ServerConfig` يمرر التوكن العشوائي للـ router الفعلي) لكن الموجّه in-process يستخدم توكن البيئة؛ الطلبات الداخلية لا ترسل `x-stremio-token` في مسار in-process → **401 لكل طلبات التطبيق** (شاشة/مكتبة معطلة).
  3. `fetch_in_process` يستخدم `usize::MAX` كحد لجسم الاستجابة → استجابة ضخمة تستهلك الذاكرة.
- كما أن `in_process_router` يقرأ `GLOBAL_STATE` ثم يبني router ويخزّنه في `OnceLock`؛ إذا تغيّر الحالة/أُعيد تشغيل الخادم، يبقى الموجّه القديم مع `AppState` قديم.

**الإصلاح:**
- لا تستخدم `from_env()` في `build_router` عندما يكون التطبيق قد مرر `ServerConfig`؛ مرّر `SecurityConfig` نفسه أو اجعل `build_router_with_security(app_state, security)`.
- في `fetch_in_process` أرفق ترويسة `x-stremio-token` (أو استخدم سياقًا موثوقًا صريحًا `TrustedInProcess` بدل تمرير الطلب عبر الحراسة).
- استبدل `usize::MAX` بحد معقول (مثل 64MB).
- أعد بناء الموجّه عند إعادة تهيئة الحالة أو خزّن الحالة داخل `OnceLock` بشكل ذري مع نفس الموجّه.

#### H1 — تنزيل مكتمل ببيانات ناقصة (Truncated download marked Completed)
**الملف:** `app/src/downloads.rs:712-772`

- بعد قراءة الجسم، لا يوجد تحقق `downloaded == bytes_total` (عند توفر `Content-Length`/`Content-Range`) قبل `tokio::fs::rename(&part_path, &job.destination)` (السطر ~763).
- عند انتهاء الاستجابة مبكرًا (خادم أغلق الاتصال أو جسم أقصر من `Content-Length`)، قد تعيد reqwest خطأ أحيانًا، لكن ليس دائمًا (خصوصًا نقل chunked أو بروكسي يغلق بنظافة) → يُعلن `Completed` وملف ناقص. في وضع الاستئناف (`resume_from > 0`)، يتحقق من `206` وبداية `Content-Range` لكنه لا يتحقق من المساواة النهائية.
- `bytes_downloaded as i64` في التقدم (تحويل نظريًا) و`f32` لنسبة التقدم.
- لا تحقق من `Content-Length` المتوقع عند عدم الاستئناف.

**الإصلاح:** بعد حلقة القراءة، إن وُجد `bytes_total` اشترط `downloaded == total` وإلا أعد `DownloadError::Incomplete` مع إبقاء `.part`؛ تحقق من `Content-Range` الكامل؛ تحقق من `Content-Length` عند البدء من الصفر.

#### M6 — إدارة اعتماد التنزيل والترويسات
**الملف:** `app/src/downloads.rs:561-590, 664, 767`

- `DownloadSource` (بما فيه `headers` التي قد تحمل `Authorization`/`Cookie`) يُخزَّن كاملًا في مخزن الاعتماد (`download-source/{id}`). يُحذف عند الاكتمال فقط (767) وعند فشل الإدراج (589). لا يُحذف عند `cancel` أو فشل دائم (`Failed`) → بقاء أسرار في keyring حتى حذف المهمة يدويًا.
- عند إلغاء التنزيل يبقى ملف `.part` بلا تنظيف (سلوك مقصود للاستئناف؟ لكن `cancel` عادة يعني إلغاءً نهائيًا؛ وثّق أو نظّف).

**الإصلاح:** احذف الاعتماد عند `cancel` (وبعد فشل نهائي إن لم يكن قابلًا للاستئناف)، ووثّق سلوك `.part`. فكّر في تشفير/تقييد الترويسات إلى `Referer/User-Agent` فقط.

#### M7 — تعقيم أسماء الملفات على Windows
**الملف:** `app/src/downloads.rs` (`sanitize_filename`، `collision_safe_path`)

- يستبدل المحارف الممنوعة `<>:"/\|?*` ومحارف التحكم، يقتطع إلى 180، يزيل المسافات والنقاط الطرفية. لكن **لا يرفض أسماء أجهزة Windows المحجوزة** (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`، وكذلك بأي امتداد مثل `CON.mp4`) → يفشل الإنشاء أو يكتب إلى الجهاز.
- `collision_safe_path` يفحص الوجود ثم يختار اسمًا (`exists` ثم إرجاع) — سباق TOCTOU بين مهمتين متزامنتين؛ الأفضل إنشاء الملف بـ `OpenOptions::create_new`.
- لا حد لطول المسار الكلي (180 حرفًا للاسم فقط + مسار الوجهة قد يتجاوز 260 على Windows).

**الإصلاح:** ارفض/عدّل الأسماء المحجوزة، تحقق من طول المسار الكامل (أو استخدم `\\?\` عند الحاجة)، واحجز المسار بـ `create_new` أو استخدم UUID عند التصادم.

#### M9 — أسرار في الذاكرة
**الملفات:** `app/src/backup.rs` (`read_secret_export` كلمة المرور `String`)، `app/src/secure_settings.rs` (مفتاح TiDB في `RwLock<Vec<u8>>`)، `app/src/downloads.rs`

- `SecretValue` في `credential-store` يصفّر عند الإسقاط، لكن النسخ النصية الأخرى (كلمة مرور التصدير/الاستيراد، مفاتيح API في الإعدادات) تبقى في الذاكرة حتى الإسقاط بلا تصفير. استخدم `zeroize::Zeroizing` أو `SecretString`.
- `backup.rs`: التصدير يقرأ الجداول كاملة في الذاكرة؛ الاستيراد يحد بحجم 128MB لكن التصدير بلا حد. المسار المؤقت `destination.with_extension("stremio-backup.tmp")` قابل للتنبؤ/pre-existing symlink (على Unix) — استخدم `tempfile` في نفس المجلد ثم `persist`/`rename`.
- التحقق من checksum ممتاز (BLAKE3)، وتشفير الأسرار اختياري جيد (Argon2 + XChaCha20-Poly1305 مع رأس/ملح/nonce). ملاحظة: نسخة ZIP نفسها (قاعدة البيانات) غير مشفرة افتراضيًا وقد تحتوي بيانات مشاهدة/ملفات تعريف — وثّق ذلك بوضوح في الواجهة (يُذكَر غالبًا).

### 3.2 متوسطة/منخفضة

- **H2 (العميل):** `app/src/updater.rs` — نفس مشكلة التحقق من `SHA256SUMS` من نفس إصدار GitHub بلا توقيع. أضف مهلة/حد حجم (تحقق من `stage_installer`/`verify_staged_installer_checksum`). التثبيت على Windows عبر مثبّت مُنزَّل؛ تأكد من التحقق من التوقيع الرقمي للمثبّت (Authenticode) إن أمكن.
- **M10 (العميل) — `expect`/`unwrap` في الإنتاج:**
  - `app/src/paths.rs:127,137` (تهيئة مسارات التطبيق — فشل الإقلاع مع رسالة panic غير ودية).
  - `app/src/localization.rs:151,153,157` (موارد Fluent المضمنة — panic إن فشل التحميل).
  - `app/src/image_cache.rs:179,183,189` (تحليل ترويسات ثابتة).
  - `app/src/community_addons.rs:408`، `app/src/diagnostics.rs:60` (روابط ثابتة).
  - `core-env/src/lib.rs:148-168` (بناء عميل HTTP بـ `expect`).
  - `core-env/src/lib.rs:517` (`expect("in-process router was just initialized")`).
  - `playback-mpv/src/actor.rs` (`wakeup_actor` + إلغاء التسجيل) و`playback-mpv/src/ffi.rs` (تحميل الرموز الديناميكية) — راجعها.
  استبدل الحرجة منها بمعالجة أخطاء وإظهار رسالة للمستخدم.
- **M11 — `deep_link.rs`:** يتحقق من مخطط `stremio`/`magnet`، ويرفض مخططات غير `http/https` في `StreamSource::Url` (اختبار موجود). `stremio://<host>/...` يتحول إلى `AddonDetails(https://<host>/...)`؛ `handle_external` يمر عبر تأكيد الروابط الخارجية (`install_external_link_confirmation`) — جيد. تأكد من أن `AddonDetails` لا يثبّت add-on تلقائيًا بلا تأكيد، وأن `list`/`search` النصية لا تُمرَّر إلى أوامر نظام.
- **L1/L2 — حجم `unsafe` وFFI:** ~274 موضع `unsafe` في العميل: `taskbar_media.rs` (~35، COM/SetWindowSubclass)، `window_events.rs` (~19، OLE drag-drop/RegisterClipboardFormatW). راجعت العينات: `SetWindowSubclass` مع `Box::from_raw` عند `WM_NCDESTROY` يبدو متسقًا، لكن يجب التحقق من:
  - `GlobalLock`/`GlobalSize`/`GlobalUnlock` في `read_wide_from_hglobal` — تأكد من تحرير القفل في كل المسارات (بما فيها `return None` بعد القفل) وإلا تسرب/قفل معلّق.
  - `subclass_proc` يستخدم `refdata` بلا تحقق من null؛ و`SetWindowSubclass` يُستدعى من `init` على خيط الواجهة — جيد.
  - `playback-mpv`: المؤشرات القادمة من libmpv (`MpvEvent`, `MpvNode`, `MpvNodeList`) تُقرأ بشروط `format`/`event_id`؛ راجع `actor.rs` لتحويل `event.data` دون تحقق من null، و`MpvNodeList` العودي لاحتمال تعمق غير محدود. `wakeup_actor` يعتمد على أن `mpv_set_wakeup_callback(NULL)` يُستدعى قبل تحرير `Arc<ActorWake>`؛ تحقق من مسار `Drop` وعند فشل التهيئة.
  - `ffmpeg_setup`/`libtorrent` في الخادم: ~22 unsafe، معظمها مولّد من autocxx.
- **M12 — Lua sandbox (`app/src/plugins.rs:120-153`):** `create_sandboxed_lua` يزيل `os`, `io`, `loadfile`, `dofile`, `require` فقط، ويحد الذاكرة (16MiB) والتعليمات (1M عبر hook). لكنه **لا يزيل** `debug`, `package`, `coroutine`, `load`, `string.dump`, `collectgarbage`. إن كانت مكتبة `debug` محمّلة (حسب إعداد mlua) فإن `debug.sethook` قادر على تعطيل مراقب التعليمات؛ كما أن `load` يسمح بتحميل كود Lua من نص (داخل نفس الصندوق). أوصِ بـ `mlua::Lua::new_with(StdLib::…, LuaOptions)` بدون `debug`/`package`، وأزل `load`/`string.dump` صراحةً. أيضًا مراقب التعليمات لا يوقف الدوال المكتوبة بـ C (مثل `string.rep` الضخم) — حد الذاكرة يخفف ذلك.
- **M13 — تحميل الإضافات المجتمعية (`community_addons.rs`):** تحقق من أن معرّف الإضافة/اسم الملف لا يسمح باجتياز مسار (`../`)، وأن فك ZIP يتحقق من المسارات (`enclosed_name`)، ويحد الحجم وعدد الملفات، ويعرض نافذة تأكيد قبل تثبيت add-on من URL خارجي.
- **M14 — `image_cache.rs`:** يجلب الصور البعيدة عبر `reqwest::Client` مباشرة (`image_cache.rs:26, 201-225`) بترويسات Origin/Referer ثابتة ومهلة 20s وحد ذاكرة/أبعاد، لكن **بلا فحص لمخطط/host الرابط** (يقبل أي URL يمرره add-on). يمكن لـ add-on خبيث أن يجعل التطبيق يجلب عناوين محلية (127.0.0.1/192.168.x/169.254.169.254) ويستنتج وجودها من نجاح/فشل التحميل (SSRF/استكشاف شبكة محلية). المخاطر محدودة لأن النتيجة صورة فقط، لكن أضف حظر العناوين الخاصة/loopback أو مرّر الطلب عبر حارس SSRF مشابه لـ `net_security`، واقبل `http/https` فقط.
- **M15 — `mpv_external_player.rs`:** يتحقق من أن الترجمة `http(s)` لكن الرابط الأساسي `url` يُضاف كوسيط أخير دون فحص بدء بـ `-`؛ إن كان مصدر الرابط تحت سيطرة add-on خبيث وبدأ بـ `-` قد يُفسَّر كخيار لمشغّل خارجي (مثل mpv). امنع القيم التي تبدأ بـ `-` (استخدم `--` قبل الرابط حيث يدعم المشغّل) وفضّل `http/https`.
- **M16 — `crash_handler.rs`:** يستخدم `/usr/bin/osascript` و`zenity`/`kdialog` مع رسالة مبنية من بيانات الانهيار؛ تُمرَّر كوسيط واحد (بعد `--` لـ osascript، `--text=` لـ zenity) — جيد، لكن راجع أي استخدام آخر لـ shell. تحقق من صلاحيات مقبس/ملفات المُبلّغ (socket محلي) لمنع انتحال تقارير الانهيار.
- **M17 — قاعدة البيانات (`app/src/db.rs`):** اتصال SQLite واحد عبر `OnceLock<AsyncMutex<Option<Connection>>>` + `DB` mutex متزامن؛ كل الاستعلامات تتسلسل على اتصال واحد، و`busy_timeout=1000ms`. قد يسبب تجمّد الواجهة عند عمليات طويلة (كتابة مكتبة كبيرة) إن نُفّذت على الـ runtime. راجع أن العمليات الثقيلة في `spawn_blocking`، وأن `LATEST_SCHEMA_VERSION=2` مع السماح بإصدارات أحدث إضافية (`0899d67`) منطقي. تأكد من نسخة احتياطية قبل الترحيل ومن الذرّية.
- **M18 — `local_library.rs`:** `item_by_id` يحمّل كل العناصر O(n)؛ `list_items` يعيد اكتشاف الترجمات الجانبية في كل نداء (بطء على مكتبات كبيرة). فكّر في فهارس/كاش. `list_roots().await.unwrap_or_default()` يخفي أخطاء DB (يجب تسجيلها). راجع اتباع الروابط الرمزية (symlink) أثناء المسح لتجنب الخروج عن الجذر/الحلقات.
- **L3 — CI/الاختبارات:**
  - `clippy.yml` يشغّل fmt + clippy (مع `-D warnings`) + tests على `ubuntu-24.04` فقط. لا يوجد بناء/اختبار على Windows رغم أن ميزات كبيرة Windows-only خارج `#[cfg(test)]` (taskbar، drag-drop، مشغّل خارجي، تثبيت التحديثات). أضف job لـ Windows على الأقل للاختبارات.
  - لا اختبارات تكامل للخادم المدمج مع التوكن/in-process (كانت ستكشف C1).
  - `security-audit.yml` موجود — راجع أنه يشغّل `cargo audit`/`deny` دوريًا ويفشل عند الثغرات.
  - اختبار libmpv الحي مُتخطّى في CI (`--skip ffi::tests::dynamically_linked_engine_should_initialize`).
  - `mpv-runtime.yml` يبني libmpv من المصدر؛ راجع تثبيت الإصدارات في السكربتات (أي `git checkout` مفتوح؟ إن وُجد pin محدد فهو جيد).
- **L4 — الاعتماديات:**
  - `Cargo.toml` يستخدم إصدارات محددة بدقة (جيد) و`Cargo.lock` يجب أن يكون ملتزمًا (تأكد).
  - `stream-server` مثبت على `rev 42d87f4` في `Cargo.toml` (جيد للتكرار) لكن يجب توثيق سياسة التحديث ومراجعة الـ diff عند الترقية. لا يوجد SBOM/`cargo deny` visible.
  - `reqwest 0.13` و`slint 1.17` حديثة؛ `vendor/i-slint-*` مستثناة من الـ workspace — تابع تحديثاتها الأمنية.
- **L5 — الصيانة/الحجم:** `app/src/mpv_integration.rs` (~242KB)، `playback-mpv/src/actor.rs` (~2.5k سطر)، `ffi.rs` (~1k)، `window_events.rs` — يوصى بتقسيم معياري وتغطية اختبارات وحدة للوحدات النقية. ~30 TODO/FIXME/HACK و~200 `unwrap/expect` (معظمها في الاختبارات، لكن ليست كلها).

---

## 4. مقارنة/انحراف عن المنبع (Fork Drift)

- العميل متقدم بـ 26 commit عن `origin/main`، منها إصلاحات أمنية/تشغيلية مهمة (UUID/UTF-8، مفاتيح توكن، رفع `panic=unwind`، تحديث stream-server، backup PIN، تحديثات RustSec).
- المخاطرة: دمج المنبع مستقبلًا سيلمس نفس الملفات الضخمة؛ يُنصح بالحفاظ على commits موضوعية صغيرة، وسم `UPSTREAM.md`/`FORK_NOTES` يوضح الفروق، واختبار انحدار للسلوك الأمني (CSRF/token/in-process).
- `stream-server` fork (`m7kor`) يحتوي 10 commits تحصين فوق المنبع؛ التثبيت بـ rev ممتاز، لكن يجب إنشاء عملية تحديث (Dependabot/مراجعة دورية) ومراقبة CVEs في الاعتماديات المتعدية.

---

## 5. ما تم التحقق منه كجيد (لا يحتاج تغييرًا عاجلًا)

- `credential-store`: تخزين عبر keyring النظام، `SecretValue` يصفّر عند الإسقاط، تحقق من `CredentialRef`.
- `backup.rs`: Argon2 + XChaCha20-Poly1305، BLAKE3 checksum، حدود حجم الاستيراد، الحفاظ على PIN الحالي، معاملة استيراد.
- `net_security.rs` في الخادم: SSRF guard شامل (عائلات IP محظورة، IPv6 mapped، DNS pinning، إعادة تحقق عند redirect، فصل auth، body limit، مقارنة توكن ثابتة الزمن).
- `ftp.rs`: خيارات curl آمنة نسبيًا (`--proto`, منع redirect لبروتوكولات أخرى، timeout، kill_on_drop).
- `cache_cleaner.rs`: تحقق من مسارات نسبية وcanonicalization.
- `plugins.rs`: عزل Lua مع حدود ذاكرة وتعليمات وإزالة وحدات نظام.
- `deep_link.rs`: تأكيد الروابط الخارجية، رفض مخططات `file://` في البث، تحليل آمن.
- `mpv_external_player.rs`: فحص مخطط الترجمة `http(s)` وبدء التشغيل بوسائط منفصلة (مع ملاحظة M15).
- `cargo fmt`/`clippy -D warnings` في CI، ووجود مجموعة اختبارات معتبرة.

---

## 6. خطة إصلاح مقترحة (بالأولوية)

1. **فورًا (P0):**
   - C1: توحيد `SecurityConfig` بين `build_router` و`from_env`، إرفاق التوكن في in-process أو مسار موثوق، حد جسم معقول.
   - C2: إلزام التوكن في standalone، فحص Origin/Referer بدقة، تحويل كل مسارات تغيير الحالة إلى POST، تقليص `is_sensitive_control_path` إلى allowlist.
   - H3: تنقيح لوج `update_settings` ونقل `bt_proxy_password` إلى keyring.
2. **قريبًا (P1):**
   - H1: تحقق اكتمال التنزيلات قبل rename.
   - H2: توقيع التحديثات + مهلة/حد حجم + hashing متدفق + تعقيم أسماء الأصول.
   - H4: إصلاح عقد `/zip/stream` في `local_addon` وإضافة اختبار تكامل.
   - H5: `panic = "unwind"` أو إزالة `unwrap` من مسارات الطلب.
   - M1/M2/M3/M4: توسيع حماية المسارات، تنقيح اللوجات، تحقق `time` و`-nostdin`/مسار ffmpeg المطلق، إزالة `set_var`.
3. **لاحقًا (P2):**
   - M5–M18، تقسيم الملفات الضخمة، إضافة Windows CI، SBOM/`cargo audit`، توثيق سياسة التحديث/التصدير غير المشفر.

---

## 7. ملحق: أوامر/مواقع رئيسية للمراجعة

- الخادم: `server/src/lib.rs:94-167, 792-823, 1028-1196`؛ `server/src/routes/{stream,archive,nzb,casting,system,subtitles}.rs`؛ `server/src/{net_security,ffmpeg_setup,ytdlp,cache_cleaner}.rs`؛ `server/src/updater/*`؛ `server/src/local_addon/mod.rs`؛ `server/src/state.rs`.
- العميل: `app/src/{main,downloads,updater,backup,deep_link,plugins,community_addons,image_cache,local_library,db,window_events,taskbar_media,mpv_external_player,mpv_integration,crash_handler}.rs`؛ `core-env/src/lib.rs`؛ `credential-store/src/lib.rs`؛ `playback-mpv/src/{actor,ffi,render,thumbnail}.rs`.
- CI: `.github/workflows/{clippy,release,mpv-runtime,security-audit}.yml`؛ `Cargo.toml`؛ `app/Cargo.toml`.

*أُعدّ هذا التقرير بمراجعة ساكنة فقط؛ يُنصح باختبارات إثبات مفهوم (PoC) للنتائج C2/M1/M3 قبل الإصلاح، وتشغيل `cargo audit`/`cargo deny` وبناء اختبارات Windows.*

---

## 8. ملحق التنفيذ: الإصلاحات المطبّقة

### 8.1 الخادم (`vendor/stream-server` @ `42d87f4` مع إصلاحات)

- **C2/M1 (CSRF والمسارات الحساسة):** أُضيف `ACTIVE_SECURITY` لاستخدام إعداد الأمان الفعلي (`SecurityConfig::from_server_config`) في `build_router` بدل إعادة قراءة البيئة. حارس `local_security_guard` يتحقق من `Origin` مقابل `Host` (نفس الأصل فقط، مع `stremio://`)، ويرفض `Sec-Fetch-Site: same-site/cross-site`، ويحظر التنقل عبر المتصفح لمسارات التحكم الحساسة، ويمنع spoofing الـ Host من أقران غير loopback. وُسِّعت `is_sensitive_control_path` لتشمل `/device-info` و`/network-info` و`/stats.json` و`/opensubHash` و`/subtitlesTracks` و`/local-addon` و`/casting/*` و`/downloader` وغيرها. (في standalone يبقى التوكن اختياريًا حسب التصميم، مع اعتماد فحص الأصل/الـ Host/Fetch-Site، ويتطلب التوكن عند ضبطه أو في التضمين داخل التطبيق.)
- **H3:** تنقيح `btProxyPassword` و`bt_proxy_password` من سجل `update_settings` قبل التسجيل. أُضيفت كتابة ذرية لملف الإعدادات/كاش المتتبعات بصلاحيات المالك فقط (`state.rs`) بدل الكتابة المباشرة.
- **H4:** وحّد `local_addon` مع `/zip/stream?key=local:{hash}&file=...`، وأُضيف سجل `archives` في الفهرس المحلي يتحقق من allowlist الأرشيفات، وتحقّق `handle_catalog` من `id` مع دعم `skip`/`search`، ورفض info-hash غير الصالح في `handle_stream`. أُصلح فحص مفتاح جلسات الأرشيف، وحدود `lz` (مدخل ومخرج) في `archive.rs` و`nzb.rs` و`ftp.rs`، وتمرير المفاتيح عبر تحقق آمن دون `unwrap`.
- **H5/M10:** تغيير `panic = "abort"` إلى `panic = "unwind"` في `vendor/stream-server/Cargo.toml`، وإزالة `unwrap` من مسارات الطلب (`stream.rs` ترويسات/مدى، `archives/zip.rs`، `compat.rs`، `hls.rs`، `playback.rs`، `jni.rs`، `main.rs`، `tray.rs`) واستخدام استرجاع الأقفال المسمومة.
- **H2/M5:** في `updater/{github,assets,staging}.rs`: مهلة HTTP، HTTPS فقط مع حد تحويلات، حد لحجم جسم الإصدارات وchecksums، قراءة متدفقة مع حد أقصى للحجم، تحقق SHA-256 متدفق، اختيار دقيق لـ `stream-server-windows-amd64.msi`، وتعقيم أسماء الإصدار/الأصول ومنع اجتياز المسارات. في العميل: جلب الإصدارات عبر `reqwest` بحد 2MiB، تنزيل مثبّت Windows مباشرة من أصل `StremioSetup-vX-x64.exe` المحدد بدقة إلى ملف مؤقت حصري مع حد 512MiB ومهلة وتحقق `Content-Length`/التدفق، ثم التحقق من SHA-256 قبل التشغيل؛ فحص checksum متدفق بحد 512MiB.
- **M2/M8:** تنقيح روابط السجلات (`redacted_url_for_log`) في `archive.rs`، ومنع تعارض مفاتيح الجلسات، وربط جلسات الأرشيف المحلي بـ `local_index.archives`، والتحقق من host/port/connections في `nzb.rs` مع SSRF.
- **M3/M4:** في `casting.rs`: تحقق `time` (منتهٍ، غير سالب، ≤ 30 يومًا)، إضافة `-nostdin`، إدارة `ffmpeg_binary()` من `ffmpeg_setup`، وحد تزامن 4 جلسات يُحفظ عبر `ChildStdoutReader::with_permit`. في `ftp.rs`: حد تزامن مماثل لـ curl مع `-nostdin`/`--max-time`. أُزيل `unsafe set_var("PATH")` من `ffmpeg_setup` واستُبدل بمسار ثنائيات مُدار داخل مجلد التطبيق، مع تحديث `ffmpeg_tools_available`/`command_available`.
- **إضافي:** حد حجم استجابة in-process في العميل 64MiB، إرفاق `x-stremio-token` للمسار الموثوق، معالجة فشل بناء HTTP clients بلا panic، وتهيئة router in-process بلا `expect`. التحقق من body/headers في `stream.rs`، وحدود تحميل yt-dlp/ffmpeg_setup/checksums مع تنظيف الملفات المؤقتة، واختبارات وحدة جديدة.

### 8.2 العميل (`stremio-native-enhanced`)

- **C1:** `core-env/src/lib.rs`: تمرير توكن `ServerConfig` إلى router in-process عبر `ACTIVE_SECURITY`، إرفاق `x-stremio-token`، حد 64MiB لاستجابة in-process، إزالة `expect` من بناء router وعملاء HTTP، وربط `server-connector` بخطأ `ok_or_else` بدل `expect`.
- **H1/M6/M7:** `app/src/downloads.rs`: خطأ `DownloadError::Incomplete`، تحقق كامل من البايتات/`Content-Range`/`Content-Length` قبل الـ rename، فحص الاستئناف، تنظيف الاعتماد/`.part` عند الإلغاء/الفشل النهائي، قفل خريطة المهام النشطة، تعقيم أسماء Windows المحجوزة (`CON`, `NUL`, `COM1`...)، وحجز اسم الوجهة بـ `create_new` لتجنب TOCTOU، مع اختبارات وحدة.
- **M9:** `backup.rs`: حد 128MiB لقاعدة البيانات، ملف مؤقت حصري مع تنظيف، وتصفير كلمة المرور/النص الصريح/المفاتيح عبر `zeroize`. `secure_settings.rs`: تصفير المفتاح القديم وذاكرة `Vec<u8>` المخبأة. أُضيف اعتماد `zeroize` للـ workspace والتطبيق.
- **M10/M11/M12/M14/M15:** إزالة `expect`/`unwrap` من `paths.rs`، `localization.rs`، `diagnostics.rs`، `main.rs`، `community_addons.rs` (`default_client` يعيد `Option` عند الفشل)، و`updater.rs`. في `deep_link.rs` و`models/addons.rs`: رفض أي مخطط غير HTTP/HTTPS أو بلا host لروابط تفاصيل الإضافة. في `plugins.rs`: إزالة `debug`/`package`/`load`/`loadstring`/`loadfile`/`dofile`/`require`/`string.dump` من صندوق Lua. في `image_cache.rs`: حظر عناوين IP الخاصة/المحجوزة (IPv4/IPv6)، تصفية نتائج DNS، والتحقق من كل تحويل HTTPS/http، وبناء الترويسات بأمان. في `mpv_external_player.rs`: رفض الروابط التي تبدأ بـ `-` أو محارف تحكم أو بلا host وفحص مخطط الترجمة، مع اختبارات.
- **M18/L2/بناء:**
  - `playback-mpv/build.rs`: إصلاح `cargo_profile_dir()` ليبحث عن أقرب مجلد `build` للأعلى بدل افتراض عدد مستويات ثابت أو الاعتماد على قيمة `PROFILE` (توافقًا مع هيكل `build/pkg/hash/out` في Cargo 1.99 والـ profiles المخصصة مثل `debugging` و`release-fast`).
  - `playback-mpv/src/actor.rs`: إضافة `WakeupCallbackGuard` يحتفظ بنسخة `Arc<ActorWake>` لضمان إلغاء تسجيل `wakeup_callback` في libmpv قبل تحرير `wake` حتى عند حدوث panic أو unwinding.
  - `app/src/taskbar_media.rs`: إضافة فحص `refdata != 0` في `subclass_proc` قبل فك المؤشر في `WM_NCDESTROY` وبقية الرسائل.
  - `app/src/local_library.rs`: تسجيل أخطاء `list_roots` و`manager.scan` و`repair_index` بدل تجاهلها بصمت. (اتضح أن `window_events.rs::read_wide_from_hglobal` يحرّر `GlobalUnlock` بالفعل، وأن `local_library.rs` يعطل `follow_links` ويتجاهل الروابط الرمزية.)
- **L3:** `.github/workflows/clippy.yml` أُضيف وظيفة `clippy-windows` (Windows runner، vcpkg، clippy/tests). `.github/workflows/security-audit.yml` أُزيل `continue-on-error` وأُضيف `cargo-deny`؛ وأُنشئ `deny.toml` (سياسات advisories/bans/sources وallowlist تراخيص).

### 8.3 تصحيح نتيجة سابقة حول الترجمات

النتيجة السابقة بأن `get_subtitles_ext` يضبط `text/vtt` خطأً لملفات ASS/SSA **غير صحيحة**:
- المسار `subtitle_proxy_response` يضبط النوع حسب الامتداد (`text/vtt` لـ VTT، `application/x-subrip` لـ SRT، `text/x-ssa` لـ ASS/SSA).
- الترجمة المدمجة (`file_idx >= 1000`) تُستخرج عبر ffmpeg بصيغة WebVTT (`-c:s webvtt -f webvtt` في `enginefs/src/engine.rs`)، لذا `text/vtt` هو النوع الصحيح.

### 8.4 حالة التحقق الفعلي

- **الخادم:** `cargo check -p server --lib --offline` نجح (مع `VCPKG_INSTALLED_DIR` و`VCPKGRS_TRIPLET=x64-windows-v3-static-md-release`). و`cargo test -p server --lib --offline` نجح: **61 نجحت، 0 فشلت، 1 متجاهلة** (منها 6 اختبارات `security_tests`).
- **العميل:** `cargo check -p core-env -p server-connector -p stremio-native --all-targets --offline` مع `STREMIO_MPV_DIR` (بسبب عدم توفر أصل MPV المثبت في الشبكة المحلية) نجح بعد إصلاح تحذير الدالة غير المستخدمة. و`cargo test -p core-env -p server-connector -p stremio-native --offline` نجح: **227 اختبارًا (214 في `stremio-native` + 13 في `core-env`) بلا فشل**.
- **جولة التحصين اللاحقة:** `cargo test -p playback-mpv --lib --offline` نجح: **58 نجحت، 0 فشلت** (تشمل تهيئة libmpv الحي مع `mpv.lock.json` المحدّث إلى `20261210` / API `2.7`). و`cargo test -p server --lib --offline -- state::tests updater::assets::tests` نجح: **6 نجحت، 0 فشلت**. و`cargo test -p stremio-native --bin stremio-native --offline -- updater::tests` نجح: **11 نجحت، 0 فشلت**. (وفي جولة سابقة نجح `cargo check -p stremio-native --all-targets --offline` و`local_library`: **2 نجحت، 0 فشلت**.)
- **التنسيق:** `cargo fmt --all -- --check` نجح في المستودع الجذر ومجلد `vendor/stream-server`.
- **CI:** لم يُشغَّل Workflow فعليًا؛ تم التحقق من صياغة الملفات فقط. وظيفة `clippy-windows` ستعتمد على رابط أصل MPV المثبت ما لم يُحدَّث `mpv.lock.json` (انظر 8.5).

### 8.5 المخاطر المتبقية (مقصودة/غير قابلة للإغلاق هنا)

1. **توقيع التحديثات (H2):** البنية التشفيرية (Ed25519 عبر `ring`) مُنفّذة ومختبرة في العميل (`app/src/updater.rs`) والخادم (`vendor/stream-server/server/src/updater/{assets,staging}.rs`) عبر التحقق من `SHA256SUMS.txt.sig` عند ضبط `STREMIO_UPDATE_PUBLIC_KEY` (64 hex chars) وقت البناء. يتبقى فقط توليد مفاتيح الإصدار الخاصة بالمشروع خارجيًا وحقن المفتاح العام في CI الإصدارات مع رفع `SHA256SUMS.txt.sig` لكل إصدار.
2. **`bt_proxy_password`:** تم نقله إلى OS keyring (`keyring 3.6.3` على Windows وLinux) مع ترحيل تلقائي ومسح النص الصريح من `settings.json` عند نجاح التخزين في keyring؛ ويبقى fallback آمن بصلاحيات المالك فقط (`0600` على Unix) في الأنظمة بلا keyring (headless/Android).
3. **تغطية المسارات:** حماية CSRF تعتمد على فحص الأصل/الـ Host/Fetch-Site وليس allowlist كاملًا لكل المسارات؛ standalone ما زال يسمح بالتوكن الاختياري افتراضيًا.
4. **`cargo audit`/`cargo deny`:** لم يُشغَّلا محليًا (غير مثبتين)؛ CI فقط هو من سيفرضهما عند الدفع.
5. **`unsafe` وFFI الكبيرة (L1/L2):** لم يُعَد تدقيق كل مواقع `unsafe` في `mpv_integration.rs`/`window_events.rs`/`playback-mpv`؛ الإصلاحات ركزت على المسارات الأمنية والوظيفية.
6. **`mpv.lock.json`:** **مُغلق.** تم التحديث إلى إصدار `20261210` (`v0.41.0-1721-gafd386480c`، API `2.7`) بعد التحقق من SHA-256 للأرشيف و`libmpv-2.dll` و`libmpv.dll.a` والترويسات والرخص، مع إبقاء الحد الأدنى المطلوب `2.5` في `pinned.rs` و`build.rs`.

### 8.6 جولة تحصين لاحقة (فوق v1.1.2)

- **نموذج allowlist افتراضي الرفض في الخادم (M1/C2):** عند ضبط التوكن أصبحت جميع المسارات تتطلب `X-Stremio-Token` باستثناء قائمة قراءة صريحة فقط: `/`، `/heartbeat`، `/favicon.ico`، `/thumb.jpg`، مسارات البث `/{hash}/{idx}` و`/stream/{hash}/{idx}`، ومسارات الترجمة `/subtitles.*` و`/{hash}/{idx}/subtitles.*`. أي مسار جديد محمي تلقائيًا. أُضيفت اختبارات وحدة واختبار تكامل حقيقي على الراوتر المدمج (`tests/embed.rs`) تتحقق من 401 بدون توكن و403 لأصل مختلف و200 للأصل نفسه.
- **توكن إلزامي للوضع المستقل:** `server` المستقل ينشئ/يقرأ `<config-dir>/auth-token` (256-bit، صلاحيات 0600 على Unix) عند غياب `STREMIO_SERVER_AUTH_TOKEN`، بدل ترك مسارات التحكم مفتوحة.
- **دورة حياة الجلسات:** إضافة `session-reaper` دوري (كل 60 ثانية) وتنظيف الجلسات المنتهية قبل فحص الخمول حتى لا تمنع جلسات الأرشيف/NZB المهجورة تحديثات الخمول أو تستنزف الذاكرة.
- **حداثة راوتر in-process (C1 المتبقي):** عدّاد أجيال `STATE_GENERATION` في `stream-server` يزداد عند تهيئة/إيقاف الحالة أو تغيير إعدادات الأمان؛ `core-env` يعيد بناء الراوتر المخبأ عند تغيّر الجيل بدل `OnceLock` الدائم.
- **مصادقة ترجمات sidecar:** إرفاق `x-stremio-token` في `mpv_subtitles::fetch_sidecar_subtitles` بعد تحويل المسارات إلى allowlist.
- **SBOM:** `scripts/generate_sbom.py` يولّد CycloneDX 1.5 حتميًا من `Cargo.lock` (1230 مكوّنًا) ويُدرج في أصول الإصدار الموقّعة ضمن `.github/workflows/release.yml`.
- **أداء المكتبة المحلية:** `item_by_id` يستعلم عن السجل المطلوب فقط بدل تحميل كل المكتبة، واكتشاف الترجمات الجانبية يقرأ كل مجلد مرة واحدة لكل نداء بدل مرة لكل فيديو (`app/src/local_library.rs`).
- **حد فك الأرشيف للمسارات المتزامنة:** حد 8 GiB ضد قنابل فك الضغط أصبح مطبقًا على `SyncCacheWriter` أيضًا (مسارات 7z/RAR) وليس فقط الكاتب غير المتزامن (`archives/cache.rs`)، مع اختبار للحد.
- **التحقق:** `cargo test -p server --lib --offline`: 69 نجحت (1 متجاهلة)؛ `cargo test -p server --test embed --offline`: 2 نجحت؛ `cargo test -p core-env --features in-process --offline`: 14 نجحت (تشمل اختبار إعادة بناء الراوتر عند تغيّر الجيل)؛ `cargo test -p stremio-native --bin stremio-native --offline local_library::tests`: 3 نجحت؛ `cargo clippy -p server --lib --tests --offline -- -D warnings` و`cargo clippy -p core-env --features in-process --all-targets --offline -- -D warnings` و`cargo clippy -p stremio-native --bin stremio-native --offline -- -D warnings` و`cargo fmt --check` نجحت.

### 8.7 هندسة المخاطر البنيوية (جولة لاحقة)

- **تجمع اتصالات قاعدة البيانات (`app/src/db_pool.rs`):** استبدال الاتصال الواحد العام (`AsyncMutex<Option<Connection>>`) بتجمع محدود (4 افتراضيًا، حد أقصى 8، قابل للضبط عبر `STREMIO_DB_POOL_SIZE`) مع `busy_timeout = 5s`. العمليات المستقلة يمكن أن تتوازى، وإغلاق التطبيق ينتظر كل الاستعارات ثم ينفذ WAL checkpoint. اختبارات: استئمارة اتصالين مع حجب الثالث، وانتظار الإغلاق للاستعارات النشطة ورفض الجديدة.
- **تفكيك `playback-mpv/src/actor.rs`:** نقل الأنظمة إلى `actor/nodes.rs` و`options.rs` و`properties.rs` و`silence.rs` و`subtitles.rs` مع إبقاء الواجهة العامة. تقليل الملف الرئيسي من ~2612 إلى ~1958 سطرًا.
- **تحصين قراءة عقد MPV:** `MAX_MPV_NODE_LIST_ENTRIES = 65_536`، التحقق الموحد من `values/keys/num` قبل بناء أي slice، واختبارات للعقد التالفة والقيم الفارغة وتهيئة الفصول.
- **تفكيك `app/src/mpv_integration.rs`:** فصل `install_callbacks` إلى `mpv_integration/callbacks.rs` و`handle_event` إلى `mpv_integration/events.rs`؛ انخفض الملف الرئيسي من ~3562 إلى ~1706 أسطر دون تغيير السلوك أو الواجهة.
- **هندسة نقل التنزيلات:** استخراج `transfer_response_to_part` مع `TransferControl`، واختبارات حقن أعطال عبر خادم TCP محلي: اكتمال عادي، رد مقطوع يحتفظ بـ `.part` ولا يكتمل، استئناف 206 يلحق البيانات ويصل للإجمالي، وإيقاف مؤقت يفرغ البيانات دون إكمال.
- **حد فك الضغط المتزامن:** إضافة اختبار فعلي يثبت أن `SyncCacheWriter` يرفض الكتابة فوق الحد ويسجل الخطأ.
- **التحقق النهائي:** `cargo test -p server --lib --offline`: 70 نجحت (1 متجاهلة)؛ `cargo test -p playback-mpv --lib --offline`: 62 نجحت؛ `cargo test -p core-env --features in-process --offline`: 14 نجحت؛ `cargo test -p stremio-native --bin stremio-native --offline -- db_pool::tests downloads::tests local_library::tests`: 13 نجحت؛ `cargo clippy -D warnings` لـ server و playback-mpv و stremio-native و core-env؛ `cargo fmt --check` للجذر والخادم.
