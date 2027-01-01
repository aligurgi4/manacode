<img width="1223" height="397" alt="image" src="https://github.com/user-attachments/assets/7e00ddf8-4bfc-4709-94b1-880583d3e7c4" />


# MANACODE

<p align="center">
  **Multi-AI Native Agent Code**
</p>

<p align="center">
  A native, multi-model AI agent coding environment for Linux.
</p>

<p align="center">
  یک محیط بومی لینوکس برای برنامه‌نویسی و کار با عامل‌های هوش مصنوعی چندمدلی.
</p>

---

## English

### What is MANACODE?

MANACODE is an open-source, Linux-native project built to bring multiple AI models, agent-driven workflows, and development tools into one integrated environment.

Its goal is to make AI more than a chat interface: MANACODE provides an agent runtime that can plan tasks, interact with tools, work with project files, and communicate with AI model providers through a modular architecture.

### Current Features

- **Rust-based Core:** Modular workspace architecture.
- **Agent Runtime:** Task planning, execution, context management, and result handling.
- **Model Provider Architecture:** Provider-independent design with an Ollama integration currently implemented.
- **Interactive CLI/TUI:** Terminal-based interface with streaming responses.
- **Filesystem Tools:** List, read, search, write, edit, and delete operations.
- **Command Execution:** Controlled command execution through the tool system.
- **Permission Management:** Configurable tool permissions and approval workflows.
- **Audit System:** Recorded tool activity and fail-closed audit handling.
- **Local IPC:** JSON-RPC 2.0 over Unix sockets.
- **Persistent Storage:** SQLite with WAL support.

### Architecture

```text
MANACODE
├── bins/
│   ├── manacoded       # Background daemon
│   └── manacode-cli    # CLI and TUI
│
├── crates/
│   ├── core            # Shared types and configuration
│   ├── ipc             # JSON-RPC communication
│   ├── store           # Persistent storage
│   ├── provider        # AI model providers
│   ├── tools           # Filesystem and command tools
│   ├── agent           # Agent runtime
│   └── testkit         # Testing utilities
│
├── apps/
│   └── desktop         # Early desktop UI scaffold
│
└── docs/
    └── architecture    # Architecture decisions and documentation
```

### Security

MANACODE is designed around explicit permissions and controlled tool execution.

- Filesystem operations use Linux security mechanisms.
- Sensitive file access is restricted.
- Mutating operations can require user approval.
- Approval tokens are bound to the operation and are one-use.
- Audit failures are handled conservatively.

**Important:** The command execution tool currently runs with the daemon user's privileges and is not an OS-level sandbox. Do not run the daemon with elevated privileges or treat it as a security boundary.

### Build and Test

Requirements:

- Linux
- Rust toolchain compatible with the project configuration
- Cargo

Build:

```bash
cargo build --workspace --locked
```

Run tests:

```bash
cargo test --workspace --locked
```

Check formatting:

```bash
cargo fmt --all -- --check
```

Run Clippy:

```bash
cargo clippy --workspace --all-targets --locked -- -D warnings
```

### Development Status

MANACODE is under active development.

The Rust core, provider integration, agent runtime, tool system, daemon, and interactive terminal interface have been implemented.

The desktop application is currently an early scaffold and is not yet integrated with the core runtime.

Some planned integrations and workflows are still under development.

---

## فارسی

### MANACODE چیست؟

MANACODE یک پروژه متن‌باز و بومی لینوکس است که با هدف ایجاد یک محیط یکپارچه برای استفاده از مدل‌های مختلف هوش مصنوعی، عامل‌های هوشمند و ابزارهای توسعه ساخته می‌شود.

هدف این پروژه فراتر از ساخت یک رابط چت ساده است. MANACODE یک محیط Agent محور فراهم می‌کند که در آن عامل هوش مصنوعی می‌تواند وظایف را برنامه‌ریزی کند، از ابزارها استفاده کند، با فایل‌های پروژه کار کند و از طریق معماری ماژولار با ارائه‌دهندگان مدل‌های هوش مصنوعی ارتباط برقرار کند.

### قابلیت‌های فعلی

- **هسته مبتنی بر Rust:** معماری ماژولار و قابل توسعه.
- **موتور Agent:** برنامه‌ریزی وظایف، اجرا، مدیریت زمینه و پردازش نتایج.
- **معماری Provider:** طراحی مستقل از ارائه‌دهنده مدل، با پیاده‌سازی فعلی Ollama.
- **رابط CLI/TUI:** محیط تعاملی ترمینال با پاسخ‌های Streaming.
- **ابزارهای فایل‌سیستم:** فهرست‌کردن، خواندن، جست‌وجو، نوشتن، ویرایش و حذف فایل‌ها.
- **اجرای دستورات:** اجرای کنترل‌شده دستورات از طریق سیستم ابزارها.
- **مدیریت دسترسی:** مجوزهای قابل تنظیم و گردش‌کار تأیید عملیات.
- **سیستم Audit:** ثبت فعالیت ابزارها و مدیریت محافظه‌کارانه خطاهای ثبت رویداد.
- **ارتباط محلی:** پروتکل JSON-RPC 2.0 روی Unix Socket.
- **ذخیره‌سازی پایدار:** استفاده از SQLite با قابلیت WAL.

### معماری پروژه

ساختار اصلی پروژه در بخش انگلیسی نمایش داده شده است. هر بخش مسئولیت مشخصی دارد و می‌تواند مستقل‌تر توسعه و آزمایش شود.

### امنیت

امنیت یکی از بخش‌های مهم معماری MANACODE است.

- عملیات فایل‌سیستم از مکانیزم‌های امنیتی لینوکس استفاده می‌کنند.
- دسترسی به فایل‌های حساس محدود شده است.
- عملیات تغییردهنده می‌توانند به تأیید کاربر نیاز داشته باشند.
- تأییدیه‌ها به عملیات مشخص متصل هستند و فقط یک‌بار قابل استفاده‌اند.
- در صورت شکست ثبت رویدادهای Audit، سیستم رویکرد محافظه‌کارانه دارد.

**نکته مهم:** ابزار اجرای دستور در وضعیت فعلی با سطح دسترسی کاربر اجرای Daemon کار می‌کند و Sandbox سطح سیستم‌عامل نیست. بنابراین نباید Daemon را با دسترسی‌های بالا اجرا کرد یا آن را یک مرز امنیتی کامل دانست.

### ساخت و آزمایش

پیش‌نیازها:

- سیستم‌عامل لینوکس
- نسخه Rust سازگار با تنظیمات پروژه
- Cargo

ساخت پروژه:

```bash
cargo build --workspace --locked
```

اجرای تست‌ها:

```bash
cargo test --workspace --locked
```

بررسی قالب کد:

```bash
cargo fmt --all -- --check
```

بررسی Clippy:

```bash
cargo clippy --workspace --all-targets --locked -- -D warnings
```

### وضعیت توسعه

MANACODE همچنان در حال توسعه فعال است.

هسته Rust، ارتباط با Provider، موتور Agent، سیستم ابزارها، Daemon و رابط تعاملی ترمینال پیاده‌سازی شده‌اند.

اپلیکیشن دسکتاپ فعلاً در مرحله اولیه توسعه قرار دارد و هنوز به هسته اصلی متصل نشده است.

برخی از یکپارچه‌سازی‌ها و قابلیت‌های برنامه‌ریزی‌شده نیز همچنان در دست توسعه هستند.

---

## License

MANACODE is licensed under either:

- MIT License
- Apache License, Version 2.0

You may choose either license.

---

<p align="center">
  **MANACODE — Build Smarter. Work Better.**
</p>

<p align="center">
  ساخته‌شده برای آینده‌ای که در آن هوش مصنوعی، ابزار توسعه‌دهنده است؛ نه فقط یک پنجره چت.
</p>
