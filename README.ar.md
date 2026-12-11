# phone-mic (النسخة العربية)

> [English README](README.md)

أداة CLI خفيفة بلغة Rust تحوّل متصفح موبايلك إلى مايكروفون لاسلكي (Wi-Fi) أو سلكي (USB) لويندوز عبر WASAPI وجهاز صوت افتراضي.

## المتطلبات

1. **بيئة Rust** (`cargo` و `rustc`)
2. **جهاز صوت افتراضي على ويندوز** حتى ترى البرامج الصوت القادم من الموبايل كمايكروفون:
   - [VB-CABLE](https://vb-audio.com/Cable/) (يرسل البرنامج الصوت إلى `CABLE Input`، ويظهر في البرامج كمايك `CABLE Output`)، **أو**
   - أي جهاز صوت افتراضي مثبّت مسبقاً (مثل جهاز AudioRelay الافتراضي)
3. **اختياري (لوضع USB):** أداة `adb` في `PATH` مع تفعيل **USB Debugging** على هاتف الأندرويد.

## طريقة التشغيل

### 1. إعداد VB-CABLE (مرة واحدة)

- حمّل [VB-CABLE](https://vb-audio.com/Cable/) وفك ضغط المثبّت (`VBCABLE_Setup_x64.exe`) داخل مجلد `./vendor/`.
- شغّل أمر الإعداد (ويعمل تلقائياً عند أول تشغيل إذا لم يكن `CABLE Input` موجوداً):

```powershell
cargo run --release -- --setup
```

- يشغّل المثبّت بصلاحيات المسؤول عند الحاجة، ويعيّن `CABLE Output` كمايكروفون افتراضي في ويندوز، وينبّهك إذا كان `CABLE Input` معيّناً كجهاز تشغيل افتراضي.

### 2. عرض أجهزة الصوت المتاحة

```powershell
cargo run --release -- --list
```

### 3. التشغيل عبر Wi-Fi (HTTPS + QR Code)

```powershell
cargo run --release
```

- يختار البرنامج تلقائياً جهاز الصوت الافتراضي الذي يحتوي اسمه على `cable input` أو `audiorelay` (وإلا يستخدم جهاز الإخراج الافتراضي مع تحذير).
- يطبع لك في التيرمنال رابطاً مثل `https://192.168.1.x:8443` مع **QR Code**.
- امسح الكود من الموبايل، ووافق على تحذير الشهادة المحلية (Self-signed) مرة واحدة، ثم اضغط **Start Mic**.

> **جدار الحماية (Windows Firewall):** إذا لم يفتح الرابط من الموبايل، اسمح لـ `phone-mic.exe` أو للبورت `8443/tcp` في Windows Defender Firewall على الشبكات الخاصة (Private).

### 4. التشغيل عبر USB (أندرويد، بدون تحذير HTTPS)

```powershell
cargo run --release -- --usb
```

- ينفّذ تلقائياً `adb reverse tcp:8443 tcp:8443` ويشغّل السيرفر بوضع HTTP (ويزيل النفق عند الإغلاق بـ Ctrl+C).
- افتح `http://localhost:8443` من متصفح الموبايل واضغط **Start Mic**.

## خيارات سطر الأوامر (CLI Options)

| الخيار | الافتراضي | الوصف |
| --- | --- | --- |
| `-l, --list` | `false` | عرض أجهزة إخراج الصوت المتاحة والخروج |
| `--setup` | `false` | فحص/تثبيت VB-CABLE من `./vendor/` وتعيين `CABLE Output` كمايك افتراضي |
| `-d, --device <NAME>` | تلقائي | جزء من اسم جهاز الصوت المطلوب (غير حساس لحالة الأحرف) |
| `-p, --port <PORT>` | `8443` | رقم البورت |
| `--http` | `false` | استخدام HTTP بدلاً من HTTPS |
| `--usb` | `false` | تشغيل `adb reverse` والبدء بوضع HTTP للاتصال عبر USB |
| `-g, --gain <FLOAT>` | `1.0` | معامل تكبير الصوت (Gain) |
| `-b, --buffer-ms <U32>` | `60` | حجم الـ Jitter Buffer المستهدف بالملي ثانية |

## أمثلة

```powershell
# اختيار جهاز محدد ورفع مستوى الصوت
cargo run --release -- --device "CABLE Input" --gain 1.5

# تقليل التأخير على شبكة قوية أو USB
cargo run --release -- --usb --buffer-ms 30

# بناء ملف exe مستقل للتشغيل المباشر (target\release\phone-mic.exe)
cargo build --release
```

## ملاحظات

- تُحفظ شهادة TLS المحلية في `%LOCALAPPDATA%\phone-mic` ويُعاد توليدها تلقائياً فقط إذا تغيّر IP الكمبيوتر على الشبكة.
- من صفحة الموبايل يمكنك تفعيل أو تعطيل **Noise Suppression** و **Auto Gain** و **Echo Cancellation** قبل الضغط على **Start Mic**، كما يمكنك حفظ الصفحة عبر **Add to Home Screen** لفتحها بضغطة واحدة لاحقاً.
