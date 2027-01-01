# تقرير مراجعة وتطوير شامل — RustyStremio

**تاريخ المراجعة:** 2027-01-01
**الفرع النشط:** `enhanced-main`
**المستودع:** `m7kor/RustyStremio` (الريموت `personal`)
**الإصدار:** `1.2.1` — بلا وسم أو Release جديد

---

## 1. الملخص التنفيذي

بعد جولة التصليب السابقة، نُفِّذ في هذه الجولة طلب المستخدم كاملاً: هندسة المخاطر المتبقية، تحسين تجربة الإقلاع، إعادة بناء نظام تحديث الإضافات، تحويل اختبار السرعة إلى أداة فعلية ذات أثر، وتقليل استهلاك الموارد.

أهم النتائج:

- ✅ **الدخول المباشر للرئيسية:** أُزيلت شاشة الإقلاع (Splash) واختيار البروفايل التلقائي عند التشغيل؛ التطبيق يستأنف البروفايل النشط ويفتح صفحة **Board** مباشرة. شاشة "Who's Watching" بقيت كخيار من قائمة البروفايل وكـ Fallback عند تعذّر تحميل البروفايل النشط. كما أُوقف فتح معالج Onboarding تلقائياً (يبقى متاحاً عبر `--onboarding`).
- ✅ **مركز تحديث الإضافات:** فحص تلقائي لبيانات manifest الإضافات المثبتة (مع تجاوز كاش HTTP حتى لا يخفي إصداراً جديداً)، كشف الإضافات التي تحتاج تحديثاً وإظهار شارة وزر **Update** على كل بطاقة، أزرار **Check updates** و**Update all**، ومفتاح **Auto-update** محفوظ في `app_config`. التحديث يستخدم `ActionCtx::UpgradeAddon` من Stremio Core فيحافظ على ترتيب الإضافات وflags والمزامنة مع الحساب.
- ✅ **اختبار السرعة أصبح مفيداً وفعّالاً:** يقيس الآن زمن الاستجابة (Latency) وسرعة التنزيل، يسجّل النتيجة في **Performance Lab** وضمن التشخيصات، ويطبّق تلقائياً حداً آمناً للتحميل = **80%** من السرعة المقاسة عبر مدير التحميل (مع إمكانية تعطيل التطبيق التلقائي). كما أُظهرت حقول **Watch region** و**Download bandwidth limit** في لوحة Operations بعد أن كانت مخفية.
- ✅ **تقليل استهلاك الموارد:** تحديد عدد خيوط Tokio (2–4 خيوط عمل و32 خيط blocking كحد أقصى)، تقليص كاشات الصور/HTTP/البث، تقليل أبعاد فك ترميز الصور، تفريغ ذاكرة الصور تلقائياً عند اكتشاف Reliability Monitor لنمو مستمر، وخفض حد اتصالات التورنت الافتراضي من 800 إلى 300.
- ✅ **هندسة المخاطر:** استخراج عمليات Backup/Restore/Diagnostics/Doctor/Speed من `main.rs` إلى `app/src/operations.rs`، إضافة `scripts/build-release.ps1` مع فحص مسبق آمن، تفعيل `secure_delete` في SQLite، توثيق رقع vendor والتحقق الآلي منها، وإضافة اختبارات للنسخ والتحديثات والإعدادات.

**حالة التحقق:** cargo check نظيف بعد تحويل `stream-server` إلى Git (6m 38s)؛ اختبارات التطبيق **309 ناجحة / 0 فاشلة / 2 متجاهلة** من أصل 311؛ اختبارات `core-env` **14/14**؛ اختبار فحص vendor نجح. **تم بناء Release جديد بنجاح** خلال **39m 32s**: `target/release/rusty-stremio.exe` بحجم **188,679,168 بايت** وSHA-256 `a8e5de52e49b16d81f5c7c6af8b12915bcbb39cb9cdc65141d2c1c3c236fd506`، واختبار تشغيل/soak دقيقة واحدة انتهى نظيفاً (`exit 0`).

---

## 2. ما تم تنفيذه بالتفصيل

### 2.1 الإقلاع المباشر وإزالة المقدمة

- أُزيلت طبقة `boot-overlay` بالكامل من `app/ui/app.slint` مع خاصية `boot-screen-visible`، وأُزيلت استدعاءاتها من `main.rs`.
- `select_startup_profile()` في `main.rs`:
  - يفحص البروفايل النشط مسبقاً (`preflight_profile`)؛ إذا كان موجوداً وسليماً يستأنفه فوراً دون إظهار شاشة الاختيار.
  - شاشة "Who's Watching" تظهر فقط إذا فشل الفحص أو حُذف البروفايل النشط (Fallback آمن).
  - أُضيف اختبار وحدة `should_auto_select_startup_profile`.
- الملاحة تبدأ دائماً على `Tab::Board` عند الإقلاع؛ الروابط العميقة/الأوامر من نسخة ثانية قد تنقل لصفحة أخرى لاحقاً.
- `models/onboarding.rs`: لم يعد المعالج يظهر تلقائياً عند أول تشغيل؛ يظهر فقط عند تمرير `--onboarding` أو `--force-onboarding` أو `--test-onboarding`.

### 2.2 مركز تحديث الإضافات

**الواجهة (`app/ui/pages/addons.slint` + `app/ui/app.slint`):**

- حقول جديدة في `AddonItem`: `update-available`, `latest-version`, `update-checking`.
- شريط أدوات ثانٍ في تبويب **Installed** يحتوي: **Check updates**، و**Update all** عند وجود تحديثات، ومفتاح **Auto-update**، ونص حالة الفحص.
- زر **Update** مع رقم الإصدار الجديد يظهر داخل بطاقة الإضافة المثبتة إذا كان هناك تحديث.

**الخلفية (`app/src/models/addons.rs`):**

- `check_addon_updates()` يفحص الإضافات المثبتة بالتوازي المحدود (6 طلبات متزامنة كحد أقصى، مهلة 8 ثوانٍ للطلب) ويتجاوز الكاش عبر `core_env::fetch_json_uncached()`.
- الإضافات المحمية (`flags.protected`) تُتخطى بأمان.
- الفحص يبدأ تلقائياً بعد 15 ثانية من الإقلاع (لا يؤخر أول إطار) ثم يطبّق التحديثات تلقائياً إذا كان `addons_auto_update=true` (الافتراضي).
- يدعم التحديث الفردي أو الجماعي عبر `UpgradeAddon`، مع إظهار أشعار نجاح وتحديث حالة القائمة.
- أُضيف اختبار لترتيب إصدارات semver (`addon_update_detection_uses_semver_ordering`).

**الإعدادات (`app/src/config.rs`):**

- `addons_auto_update: bool` (افتراضي `true`) و`auto_apply_speed_test_limit: bool` (افتراضي `true`) مع ترقية `config_version` إلى 4.

### 2.3 اختبار السرعة الفعّال

**`app/src/network_tools.rs`:**

- `SpeedTestResult` أصبح يحمل: `latency_ms`، `endpoint_host`، و`recommended_download_limit_bps()`.
- القياس يفصل زمن الاستجابة (حتى بدء الاستجابة) عن زمن تنزيل الجسم، ويحدّد مهلة الطلب بـ 60 ثانية.
- دالة `recommended_download_limit_bps()` تحسب 80% من السرعة المقاسة مع اختبارات.

**التكامل (`app/src/operations.rs` + `app/src/performance_lab.rs`):**

- عند النجاح: إذا كان `auto_apply_speed_test_limit` مفعلاً يُكتب حد التحميل في `app_config` ويُطبَّق فوراً على `DownloadManager`، وتُحدَّث قيمة `operations-bandwidth-mbps` في الواجهة.
- `performance_lab::record_speed_test()` يخزّن سجلاً من نوع `speed_test` مع `NetworkMetrics` في `performance/lab.jsonl` ويظهر ضمن التشخيصات (`latest_speed_test`).
- لوحة Operations تعرض الآن: عنوان Endpoint القابل للتعديل، زر Run Speed Test، Toggle لتطبيق الحد تلقائياً، وحقول Region وBandwidth مع زر Save Network، في صفوف مضغوطة تناسب نافذة 720px.

### 2.4 هندسة استهلاك الموارد

| المجال | قبل | بعد |
|---|---|---|
| خيوط Tokio | عدد أنوية الجهاز (12 هنا) + blocking غير محدود فعلياً | 2–4 خيوط عمل + 32 blocking كحد أقصى |
| كاش الصور في الذاكرة | 32 MiB أساسي + 64 MiB مؤقت | 24 MiB أساسي + 48 MiB مؤقت (TTL 45 ثانية) |
| فك ترميز الصور | 1920×1920 | 1600×1600 |
| تزامن الصور | 8 تنزيلات / 3 فك ترميز / 16 عامل | 6 / 2 / 8 |
| كاش الصور على القرص | 1.5 GiB | 1 GiB |
| كاش HTTP في قاعدة البيانات | 256 MiB | 128 MiB |
| كاش البث الافتراضي | 10 GiB | 4 GiB |
| حد اتصالات التورنت | 800 | 300 (مع ترحيل القيمة القديمة 800) |
| ذاكرة الصور تحت الضغط | لا تفريغ تلقائي | تفريغ تلقائي عند تحذير نمو الذاكرة في Reliability Monitor |

- بُني Tokio runtime يدوياً في `main()` بحدود واضحة، مع الحفاظ على `spawn_blocking` للعمليات الثقيلة.
- أُبقي على `mimalloc` ونظام الكاش المحسّن، ولم تُحدث تغييرات على جودة التشغيل.

### 2.5 هندسة المخاطر الموثقة

1. **ضخامة `main.rs` / `actor.rs`:** extracted `app/src/operations.rs` (~565 سطراً) يحتوي Backup/Restore/Diagnostics/Stream Doctor/Performance Lab/Speed Test/customization، فانخفض `main.rs` من ~2,800 إلى ~2,430 سطراً. `actor.rs` بقي كما هو عملياً مع وحداته الفرعية الحالية (خطر متوسط متبقٍ).
2. **`unsafe`:** بقي 249 موضعاً معظمها Windows/MPV FFI، والحدود موثقة في `FFI_SAFETY.md` مع `deny(unsafe_op_in_unsafe_fn)`.
3. **زمن بناء Release:** أُضيف `scripts/build-release.ps1` مع فحص أمان (يمنع الكتابة فوق ملف قيد التشغيل، يتحقق من مفتاح Ed25519، يعرض الزمن والحجم وSHA-256)، مع الإبقاء على ThinLTO/profile fast. زمن البناء الأول ما زال طويلاً بطبيعة الاعتماديات.
4. **حجب الإضافات الخارجية:** stale cache + retry + Stream Doctor موجودة، وأُضيف توجيه أوضح في Stream Doctor يشمل فحص DNS/VPN/الشبكة والاعتماد على الكاش المحلي.
5. **اختبار Soak:** شُغِّل soak قصير (دقيقة واحدة، 12 عينة، exit 0) على نسخة Release الجديدة؛ soak الساعتين الكامل ما زال خطوة مراقبة مؤجلة.
6. **اختبار تحديث موقّع end-to-end:** اختبارات التوقيع والتحقق الشاملة موجودة، واختبار تسليم المثبّت (`installer_handoff`) قائم. التثبيت الفعلي على VM معزول ما زال خطوة يدوية موصى بها.
7. **قفل `target/release` أثناء التشغيل:** يُعالجه `scripts/build-release.ps1` عبر `-StopRunning` أو خطأ واضح.
8. **قاعدة البيانات غير مشفرة:** أُضيف `PRAGMA secure_delete = ON`، والملفات محمية بـ DACL/صلاحيات المالك، والأسرار نفسها في OS vault. التشفير الكامل للملف نفسه يبقى بنداً مقصوداً (ميزة Turso encryption تجريبية، وترحيل قاعدة قائمة قد يكون خطِراً) ويُنصح بتشفير القرص.
9. **سكربتات Python:** Python ليس مطلوباً للتشغيل أو RustySubs؛ أُضيف `scripts/README.md` يوضح أن السكربتات الاختيارية للـ CI/الإصدار فقط، والقوائم القياسية فقط.
10. **الفروع/مسارات العمل القديمة:** يُحدَّث `main` المحلي بعد الدفع؛ مسارات العمل القديمة فيها تغييرات غير محفوظة فتُركت كي لا يُفقد عمل المستخدم.
11. **تحذير chrono (RUSTSEC):** ما زال مستثنى في `deny.toml` لأنه unmaintained فقط ولا يوجد بديل مباشر دون تغيير واسع؛ يُراجع دورياً.
12. **رقع vendor:** أُزيل `vendor/stream-server` ونُقلت الترقعة إلى مستودع `m7kor/stream-server` كمصدر وحيد؛ بقي `vendor/i-slint-*` مع `PATCHES.md` وسكربت التحقق.

### 2.6 توحيد `stream-server` مع مستودع `m7kor/stream-server`

- استُبدل اعتماد المسار المحلي `path = "vendor/stream-server/server"` باعتماد Git مثبّت:
  `stream-server = { git = "https://github.com/m7kor/stream-server", rev = "f28f66f93a60364bb5a25a985fc0de7dd0516fd3", package = "server", default-features = false, features = ["libtorrent"] }`.
- حُذف مجلد `vendor/stream-server` بالكامل (990 ملفاً متتبعاً) بعد أن استوعب مستودع `m7kor/stream-server` ترقيع RustyStremio (إلغاء seeding، التوكن/الـ allowlist، حماية SSRF، حدود الكاش/المعمارية، المخزن المؤقت 4 GiB وحد الاتصالات 300، وغيرها).
- حُدّث `Cargo.lock` ليثبّت حزم `server`, `enginefs`, `libtorrent-sys`, `async-rar`, `async-sevenz` من نفس الـ rev، وحُدّثت `scripts/README.md` و`scripts/verify-vendor-patches.ps1` و`README.md` لإزالة أي إشارات إلى نسخة vendor القديمة.

---

## 3. البنية والمقاييس

### 3.1 الكرات وحجم الكود

- `app` (الواجهة ومنطق التطبيق): ~100 ملف Rust، منها `operations.rs` الجديد (~565 سطراً).
- `playback-mpv`: FFI + actor + مشغّل معاينة/thumbnail.
- `core-env`: Env + HTTP cache + addon health + تكامل Core.
- `installer`, `debrid`, `media-integrations`, `server-connector`, `stream-ranking`, `credential-store`.
- `stream-server` (اعتماد Git مثبّت من `m7kor/stream-server` عند `f28f66f9`): سيرفر البث المدمج (Axum + libtorrent) + `enginefs`، مع `default-features = false` و`features = ["libtorrent"]` بعد إزالة `vendor/stream-server` بالكامل.
- `vendor/i-slint-core` و`vendor/i-slint-renderer-skia`: نسخ Slint محلية مع رقع أداء التمرير.

### 3.2 التقنيات

- Slint 1.17.1 + Skia/OpenGL، `libmpv` أصلي مع `mpv.lock.json`، Turso/SQLite محلي، `stremio-core` عند rev `4562b37`.
- workspace من 9 أعضاء + vendor مستبعد + حزم فرعية.
- حالة الاختبارات الحالية: التطبيق: 311 اختباراً (309 ناجح، 0 فاشل، 2 متجاهل)، `core-env`: 14/14..

---

## 4. الأمان والخصوصية

| المجال | الحالة |
|---|---|
| أسرار الدخول والمفاتيح | Windows Credential Manager / Keychain / Secret Service عبر `credential-store`، مع بقاء خدمة `stremio-native` للتوافق. |
| النسخ الاحتياطية | التحقق من BLAKE3/Schema/FK/Integrity، استبدال ذري، تشفير `secrets.enc` عند التضمين بـ XChaCha20-Poly1305 + Argon2id. |
| التشخيصات | حجب الرموز والـ Headers والاستعلامات الحساسة؛ وتشمل الآن نتائج Reliability وPerformance Lab (بما فيها Speed Test) وStream Doctor. |
| التحديثات | توقيع Ed25519 لـ `SHA256SUMS.txt`، رفض التوقيع المفقود في release، واختبارات تلاعب شاملة. |
| الشبكة المحلية | loopback + توكن عشوائي 256-بت لكل تشغيل؛ standalone يفرض توكن. |
| الخصوصية | لا Analytics (ميزة `stremio-core` معطلة)، ولا تيليمتري. |
| SSRF/الملفات | حراس DNS/SSRF، حدود أحجام، منع اجتياز المسارات. |
| قاعدة البيانات | `secure_delete` + DACL/صلاحيات مالك + الأسرار خارج القاعدة. التشفير الكامل للملف غير مفعّل بعد؛ الاعتماد على حدود حساب النظام وتشفير القرص. |

---

## 5. التحقق والأداء

### 5.1 الفحوصات

| الفحص | النتيجة |
|---|---|
| `cargo check --offline -p rusty-stremio --all-targets` | ✅ نجح بعد تحويل stream-server (6m 38s، بلا أخطاء) |
| `cargo test --offline -p rusty-stremio --bin rusty-stremio` | ✅ 309 ناجح / 0 فاشل / 2 متجاهل (311 إجمالاً) |
| `cargo test --offline -p core-env --lib` | ✅ 14/14 |
| `scripts/verify-vendor-patches.ps1` | ✅ نجح (رقع Slint موجودة) |
| إصلاح سباق اختبار إلغاء التحميل | ✅ جُعل الإلغاء حتمياً (`biased` + فحص مسبق) والاختبار نجح |
| `scripts/build-release.ps1 -Offline` (مع مفتاح التوقيع) | ✅ نجح خلال **39m 32s**؛ الحجم 188,679,168 بايت؛ SHA-256 `a8e5de52e49b16d81f5c7c6af8b12915bcbb39cb9cdc65141d2c1c3c236fd506` |
| `scripts/soak-test.ps1 -DurationMinutes 1 -SampleSeconds 5` | ✅ 12 عينة، إغلاق نظيف `exit 0`، جاهزية الواجهة 188 ms |

### 5.2 الأداء المتوقع

- تقليل خيوط Tokio وكاشات الصور يقلل الذاكرة والـ handles في الجلسة الخاملة.
- تفريغ كاش الصور عند نمو الذاكرة يخفف الذروة أثناء تصفح مكتبات كبيرة.
- خفض حد اتصالات التورنت الافتراضي يقلل الضغط عند فتح أكثر من تورنت.
- قياس الجولة الجديدة (بيانات جديدة كلياً، أول تشغيل): جاهزية الواجهة **188 ms**؛ خلال soak دقيقة واحدة بلغت ذروة Working Set **496.5 MiB** لمجموع العملية + مراسل الانهيار (450.7 + 17.9) وPrivate **927.1 MiB** وThreads 134 وHandles 1671، مع إغلاق نظيف `exit 0`. الجلسة تضمنت تنزيل yt-dlp واستخراج 39 shader لأول مرة وتحميل كتالوجات البداية، لذلك ليست مقارنة مباشرة بقياس 201.5 MiB السابق القصير.

---

## 6. المخاطر المتبقية وخطة ما قبل 2.0

| # | البند | الحالة بعد الجولة | الإجراء المقترح |
|---|---|---|---|
| 1 | `actor.rs` (~2,000 سطر) | جزئي: استُخرجت `operations.rs` من `main.rs` | تقسيم تدريجي لـ actor (spatial audio / command handler) مع اختبارات. |
| 2 | 249 موضع `unsafe` | موثق + `deny` | مراجعة دورية واختبارات ضغط FFI. |
| 3 | زمن بناء Release (~32–40 دقيقة) | سكربت بناء آمن مضاف؛ القياس الأخير 39m 32s | استخدم `-Fast` للتطوير أو `sccache` إن توفر. |
| 4 | حجب مضيفات الإضافات | stale cache + retry + Doctor + توجيه أوضح | إرشاد مستخدم عند حجب DNS/VPN + مزود ميتاداتا بديل اختياري. |
| 5 | اختبار Soak طويل | شُغِّل قصير (دقيقة) بنجاح؛ soak الساعتين متبقٍ | تشغيل 120 دقيقة مع جلسة MPV وحلقة RustySubs إن أمكن. |
| 6 | تثبيت تحديث موقّع فعلي | اختبارات وحدة شاملة + تسليم المثبّت | تجربة على VM معزول مع Release تجريبي. |
| 7 | قفل EXE أثناء البناء | يُعالجه `build-release.ps1` | استخدم السكربت دائماً للإصدارات. |
| 8 | قاعدة البيانات غير مشفرة | `secure_delete` + صلاحيات + vault | تقييم Turso encryption عند استقرارها مع خطة ترحيل ونسخ احتياطي. |
| 9 | سكربتات Python للـ CI | موثقة كأدوات تطوير/إصدار فقط | لا تؤثر على التطبيق أو RustySubs. |
| 10 | فروع/worktrees قديمة | يُحدَّث `main` المحلي؛ تبقى worktrees المتسخة للمستخدم | تنظيفها يدوياً بعد دمج ما يحتاج. |
| 11 | RUSTSEC chrono | مستثنى موثق | مراجعة دورية مع تحديث الاعتماديات. |
| 12 | رقع vendor | ملاحظات + سكربت تحقق | اتباع خطوات PATCHES.md عند التحديث. |

**أولويات مقترحة:**

1. **P0:** تشغيل Soak لمدة ساعتين على نسخة Release ومراقبة الذاكرة/CPU/Handles/Threads.
2. **P0:** تجربة تحديث موقع على VM معزول (Release تجريبي + توقيع + تثبيت + إعادة تشغيل).
3. **P1:** إعادة بناء حزم الإصدار عبر `setup\create_setup.cmd` والتحقق من المثبّت.
4. **P1:** استخراج وحدتي spatial audio وcommand handler من `playback-mpv/src/actor.rs`.
5. **P2:** تشغيل CI الكامل بعد الدفع ومراجعة أي تحذيرات.

---

## 7. حالة Git

- تم عمل commit `a807d79` ودفعه إلى `personal/main` (ويشمل توحيد stream-server وكل ميزات الجولة)، وحُدِّث فرع `main` المحلي إلى نفس الكوميت.
- أُعيد بناء `target/release/rusty-stremio.exe` بنجاح من هذا الكود (39m 32s) مع مفتاح Ed25519 العام الصحيح.
- لم يُنشأ Tag أو Release جديد، والحزم القديمة في `artifacts/` ما زالت محذوفة كما في جولة التنظيف السابقة.

---

## 8. جولة الهندسة الإضافية بعد جولة الوكلاء (commit `f807182`)

أُضيفت جولة ثانية من التدقيق والإصلاحات على مستوى الكود والبناء والأمان:

- **تشفير قاعدة البيانات:** أصبحت قواعد Turso الجديدة مشفرة افتراضياً بـ `aegis256` بمفتاح 256-بت في OS credential vault (`database/encryption-key`)، مع ترحيل آمن للقواعد النصية الحالية (Checkpoint + نسخة سلامة + تحقق صفوف/مفاتيح/سلامة + استبدال ذري) و Rollback وFallback آمن عند فشل الـ Vault. تُحذف نسخ السلامة النصية والنسخ الداخلية القديمة بعد نجاح الترحيل مع إبقاء نسخ المستخدم الاحتياطية في `backups/`. الاستعادة تحافظ على وضع التشفير وتعيد إنشاء الماركر.
- **اكتشاف مهم أثناء الاختبار:** `PRAGMA foreign_key_check` غير مدعوم فعلياً في Turso 0.7 (يُرجع بلا أخطاء دون فحص). استُبدل بفاحص صريح يقرأ `PRAGMA foreign_key_list` لكل جدول وينفذ استعلامات anti-join للتحقق من المفاتيح الأجنبية، ويُستخدم في ترحيل التشفير وفي تحقق الاستعادة.
- **استعادة آمنة عند الفشل:** إذا فشل استبدال قاعدة البيانات بعد إغلاق المقابض، يعيد التطبيق فتح القاعدة الأصلية ويعيد تفعيل `core-env` (`reactivate_database`) بدلاً من ترك الجلسة بلا قاعدة بيانات حتى إعادة التشغيل.
- **إصلاحات سلوكية:** ترحيل `F11` يتجنب الآن تعيين اختصار يتعارض مع أي إجراء في أي سياق (وليس نفس السياق فقط)؛ أسماء الأفلام الرقمية مثل `1917` أصبحت تُستخرج بشكل صحيح في RustySubs؛ روابط Terms/Privacy في شاشة الحساب تعمل وتفتح المتصفح؛ شاشة التقويم لغير المسجلين تعرض زر تسجيل الدخول؛ شاشة تفاصيل التورنت تعرض زر Retry عند فشل الجلب.
- **تدقيق unsafe/FFI:** إصلاح تسريب/استخدام-بعد-التحرير في `preview.rs` و`thumbnail.rs` عبر `WakeupGuard`، وتنظيف Taskbar/Window Events/Lock Handler، وتوثيق جميع المواضع (259 موضعاً، 0 بدون تبرير) مع `scripts/check-unsafe-safety.ps1`.
- **البناء والتقسيم:** تثبيت `-Zthreads=0` التكيفي، وإصلاح `app/build.rs` الذي كان يمسح ملفات الترجمة كل مرة، وإضافة أوضاع `-Check/-Dev/-Fast/-NoLto/-Timings`، وتقسيم `actor.rs` (`actor/spatial.rs`) و`main.rs` (`startup.rs`) دون تغيير السلوك.
- **التحقق الفعلي:** `cargo check --offline -p rusty-stremio --all-targets` ناجح؛ `cargo clippy --offline -p core-env --lib --tests -- -D warnings` و`cargo clippy --offline -p rusty-stremio --all-targets -- -D warnings` ناجحان بدون تحذيرات؛ اختبارات `core-env` 18/18 ناجحة؛ اختبارات التطبيق 365 ناجحة و0 فاشلة و2 متجاهلة (اختبار SubDL الحي واختبار ffmpeg الصوتي)؛ `cargo fmt --all -- --check` ناجح؛ فحوصات `check-unsafe-safety.ps1` (259 موضعاً، 0 بدون تبرير) و`verify-vendor-patches.ps1` ناجحة؛ بناء Debug نهائي ناجح (6m 03s) مع Smoke تشغيل حقيقي لقاعدة مشفرة (`Turso` header، `encrypted=true`) وإغلاق نظيف.

### المخاطر المتبقية بعد الجولة
- تشفير Turso تجريبي (0.7) ويعتمد على توفر OS vault؛ فقدان مفتاح قاعدة مشفرة يمنع الفتح (سلوك مقصود وآمن) ويحتاج نسخاً احتياطية دورية.
- نسخ المستخدم الاحتياطية ZIP تبقى JSON غير مشفرة إلا عند اختيار تضمين الأسرار بكلمة مرور؛ يجب توثيق ذلك للمستخدم.
- لم يُجرَ بعد اختبار Soak طويل أو تجربة تثبيت/تحديث على VM معزول، ولا توجد تغطية GUI آلية شاملة للواجهة Slint.
- `ThemeConfig` لا يحفظ خلفية مستقلة عن الـ palette (اختيار Wallpaper فقط) وهي ميزة مستقبلية وليست عطلاً حالياً.
