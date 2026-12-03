# NEXUS MC

Компактный лаунчер Minecraft Java Edition и локальный хостинг серверов для
Windows 10/11 x64, написанный на Rust. Поддерживает Vanilla, Fabric, Forge,
NeoForge и Quilt, автоматически подбирает Java, загружает официальные
библиотеки, ресурсы и клиент, работает с каталогом Modrinth и опубликованными
сборками NEXUS Workspace. Интерфейс — WebView2-экран (HTML/CSS/JavaScript)
поверх Rust-backend с оформлением Classic и Neon.

> **Оффлайн-профиль.** Лаунчер реализует только локальный никнейм. Авторизация
> Microsoft/Mojang, вход в Realms и серверы с `online-mode=true` не поддерживаются.
> Локальный сервер создаётся с `online-mode=true`; чтобы подключиться к нему
> оффлайн-профилем, переключите `online-mode=false` в `server.properties`.
> Это не обход авторизации и не полноценная учётная запись Minecraft.

## Возможности

- Актуальный список версий из официального `version_manifest_v2.json`:
  Release, Snapshot и старые версии (включая 1.0).
- Проверка совместимости Fabric через Fabric Meta API, список совместимых
  версий Fabric Loader и автоматический выбор последней стабильной сборки.
- Forge и NeoForge: список сборок строится из официальных Maven-метаданных
  `maven-metadata.xml` и Forge `promotions_slim.json`, без таблиц совместимости.
  Для Forge доступны метки Recommended/Latest, для NeoForge — Stable/Beta/Alpha.
- Выбор конкретной сборки Fabric, Forge, NeoForge или Quilt в интерфейсе; сборка
  закрепляется в `instance.json` и повторно используется при восстановлении
  инстанса.
- Автоматическая фильтрация загрузчиков по выбранной версии Minecraft в форме
  создания инстанса: Fabric/Quilt проверяются через их Meta API, Forge/NeoForge —
  по официальным Maven-метаданным, а недоступные варианты скрываются из списка.
- Установка Forge/NeoForge официальными установщиками (`--installClient`) в
  каталог инстанса. Для старых версий поддерживаются `versionInfo`-профили и
  клиентские/universal-архивы Forge (1.1–1.5.1) с объединением классов в
  изолированный клиентский JAR.
- Проверка `inheritsFrom` установщика и соответствия выбранной версии Minecraft,
  а также SHA-1/SHA-256 самого установщика, если репозиторий публикует хэши.
- Автоматическое определение Java по `javaVersion.majorVersion` конкретной версии
  и загрузка соответствующего Mojang Java Runtime (8, 16, 17, 21, 25 и будущие
  версии, присутствующие в официальном манифесте). Для установщика при
  необходимости выбирается более новая Java по версии class-файлов.
- Загрузка клиента, библиотек, natives, индекса ресурсов, всех asset-объектов и
  конфигурации log4j.
- Проверка SHA-1/SHA-256 и размера всех файлов, для которых метаданные содержат
  контрольные суммы.
- Возобновление прерванных загрузок через HTTP `Range`, повторные попытки при
  сетевых ошибках и при повреждённых файлах.
- Кэш метаданных с TTL и fallback на устаревший кэш при недоступности сети;
  список сборок загрузчиков можно принудительно обновить.
- Полностью изолированные инстансы: отдельные библиотеки, ресурсы, версии,
  natives, миры, настройки и JVM-аргументы.
- Создание, переименование, удаление, установка/восстановление и запуск инстансов.
- Живой прогресс, текущая фаза операции и понятные ошибки в интерфейсе.
- Встроенный каталог Modrinth: моды, модпаки, ресурспаки и шейдеры, поиск с
  динамическими фильтрами (версия Minecraft, загрузчики, категории, окружение,
  тип выпуска, лицензия, открытый исходный код, минимум загрузок, сортировка).
- Автоматический подбор только фактически совместимых версий по массивам
  `game_versions` и `loaders` из Modrinth API, проверка `environment`,
  обязательных/опциональных/встроенных/несовместимых зависимостей.
- Установка файлов по прямым URL Modrinth с проверкой SHA-512/SHA-1, прогрессом
  в общем виджете задач, уведомлениями, удалением и проверкой обновлений.
  Контент пишется только в папку выбранного инстанса (`mods/`,
  `resourcepacks/`, `shaderpacks/`), модпаки `.mrpack` распаковываются с
  проверкой индекса и overrides.
- Отдельная страница каждого инстанса: обзор установки, управляемые моды,
  ресурспаки и шейдеры, список локальных файлов, распознанных по SHA-1,
  редактор конфигураций из `config/` и корня игры, просмотр логов и настройки.
- Удаление отдельных компонентов, переход к папке игры и запуск каталога
  Modrinth сразу для выбранного инстанса.
- Подробные логи лаунчера и отдельный лог процесса Minecraft.
- Оформление Classic с пользовательским фото или зацикленным видео на фоне,
  регулировкой затемнения/размытия и выбором цветовой палитры (пресеты или
  свой акцентный цвет).
- Оформление Neon со стеклянными панелями, цианово-магентовой палитрой и
  интерактивным 3D-фоном из кубов на Three.js. Сцена работает оффлайн, может
  ставиться на паузу при неактивном окне и отключается при reduced motion или
  недоступном WebGL.

### NEXUS Workspace

- Отдельная вкладка **NEXUS Workspace** с каталогом опубликованных сборок,
  иконками, описаниями, релизами, changelog, версией Minecraft, загрузчиком и
  требованиями Java.
- Подключение по логину и паролю NEXUS либо по готовому токену лаунчера.
  Запрашиваются scope `launcher.catalog` и `launcher.artifacts`; токен
  шифруется Windows DPAPI и не попадает в `config.json`, логи или WebView.
- Приватные сборки видны только владельцу токена; каталог и манифесты
  запрашиваются через `/api/v1/launcher/*`, файлы — только через
  `/api/v1/launcher/artifacts/{id}`.
- Установка создаёт отдельный инстанс с названием сборки, ставит точную версию
  Minecraft и загрузчика из манифеста, подбирает Java по `java.major`/`java.min`
  и размещает файлы строго по `path` внутри игрового каталога инстанса.
- `required: true` устанавливается автоматически, `required: false` можно
  выбрать в карточке релиза. Файлы со стороной `server` в клиент не попадают.
- Размер и SHA-256 проверяются до публикации файла; совпадающие файлы не
  скачиваются повторно. Небезопасные пути (`..`, абсолютные, UNC, ADS,
  зарезервированные имена Windows, коллизии без учёта регистра) отклоняются,
  как и символические ссылки/reparse points.
- Обновления скачивают только изменённые и отсутствующие файлы, сохраняют
  резервную копию заменяемых и удаляемых управляемых файлов, не трогают
  пользовательские файлы и откатываются из журнала после прерванной операции.
- Прогресс отображается в общем виджете задач, результаты и ошибки — в
  уведомлениях и истории действий.

### Локальные серверы

- Отдельный раздел «Серверы»: независимые папки, миры, `mods`, `plugins`,
  `config`, `libraries`, логи и JVM-настройки для каждого сервера.
- Ядра Vanilla, Paper, Purpur, Fabric, Forge и NeoForge. Версии и сборки
  берутся из официальных API/репозиториев (Mojang, Paper Fill v3, Purpur v2,
  Fabric Meta/Installer, Forge/NeoForge Maven и официальные установщики).
- Автоматический подбор Java: `javaVersion.majorVersion` Mojang, требования
  загрузчика и class-версия серверного артефакта, затем Eclipse Temurin JRE
  через Adoptium API (с официальным списком доступных версий).
- Создание, переименование, клонирование и удаление серверов, настройка
  минимальной/максимальной RAM, JVM-аргументов и порта.
- Панель мониторинга: Online/Offline/Starting/Stopping/Crashed, uptime, CPU/RAM,
  размер папки, игроки через Server List Ping, TPS/MSPT только при наличии
  реальных данных, графики CPU/RAM/сети. Сеть помечена как системная: Windows
  не публикует счётчики сетевого трафика отдельного процесса.
- Интерактивный терминал: stdout/stderr/stdin, история команд, поиск, очистка,
  автопрокрутка, ограниченный буфер, временные метки, цвета ошибок и
  предупреждений, остановка командой `stop` и перезапуск.
- Файловый менеджер с защитой от `..`, абсолютных путей, ссылок и reparse-точек:
  просмотр, создание, переименование, перемещение, удаление, загрузка,
  скачивание и редактор с подсветкой. Быстрый доступ к `mods`, `plugins`,
  `config`, мирам, логам, `server.properties`, `eula.txt` и `user_jvm_args.txt`.
- Modrinth для серверов: автоматические фильтры по ядру/версии/загрузчику,
  серверному окружению и типу контента (моды, плагины, датапаки), фильтры
  категорий, автора, лицензии, open source, даты обновления и популярности.
  Установка с проверкой хешей, обязательными зависимостями и обновлениями.
- EULA не изменяется автоматически: `eula=true` записывается только после
  явного подтверждения в интерфейсе.
- Мир архивируется в `backups/` перед переустановкой/обновлением ядра, а также
  вручную по кнопке «Резервная копия мира» (основной мир, Nether и End).
- `server.properties` создаётся с `online-mode=true`. Для игры оффлайн-профилем
  переключите `online-mode=false` в файловом менеджере или вручную: лаунчер
  намеренно не меняет этот параметр без действия пользователя.

Диагностический CLI (тот же backend, без окна):

```powershell
cargo run --bin server_tool -- versions --core paper --mc 1.21.4
cargo run --bin server_tool -- install --name Test --core fabric --mc 1.21.4
cargo run --bin server_tool -- run --name Test --accept-eula true
```

Дополнительно доступны команды `list`, `mr`, `mrupdates` и `mrinstall` для
проверки каталога Modrinth и управления серверным контентом.

## Скриншоты

![Интерфейс NEXUS MC](docs/screenshot.png)

![Панель локального сервера](docs/server.png)

## Сборка

Требования: Windows 10/11 x64, интернет, Rust toolchain с MSVC и
Microsoft Edge WebView2 Runtime (в Windows 10/11 обычно уже установлен).

```powershell
rustup default stable-x86_64-pc-windows-msvc
cargo build --release
```

Готовые файлы: `target\release\nexus-mc.exe` и диагностический
`target\release\server_tool.exe`.

Установщик для Windows (Inno Setup 6):

```powershell
winget install --id JRSoftware.InnoSetup -e
powershell -ExecutionPolicy Bypass -File installer\build.ps1
```

Готовый установщик: `dist\NEXUS-MC-Setup-0.1.0.exe`. Скрипт собирает
release-бинарники (если не указан `-SkipBuild`) и упаковывает лаунчер,
`server_tool.exe`, иконку, README и лицензию. Установка выполняется для
текущего пользователя, без прав администратора, в
`%LOCALAPPDATA%\Programs\NEXUS MC`. При удалении данные лаунчера, созданные
инстансы, серверы и Java Runtime не затрагиваются.

Логотип и иконки генерируются из `assets\nexus-logo.png`:

```powershell
python -m pip install pillow
python installer\make-icon.py
```

Запуск из исходников:

```powershell
cargo run
```

## Использование

1. При первом запуске пройдите два шага приветствия: выберите оформление
   (**Classic** или **Neon**) и создайте локальный аккаунт — никнейм
   (3–16 символов: латиница, цифры, `_`). Мастер показывается один раз; позже
   никнейм и стиль можно изменить в **Настройках** (вкладки «Аккаунт» и
   «Интерфейс»).
   В оформлении **Classic** там же можно поставить собственное фото или
   зацикленное видео на фон, настроить затемнение и размытие, а также выбрать
   цветовую палитру интерфейса (включая свой акцентный цвет).
2. Слева укажите название, выберите версию Minecraft и загрузчик, нажмите
   **Создать инстанс**. Для Fabric, Forge, NeoForge и Quilt можно выбрать
   конкретную сборку загрузчика; по умолчанию используется последняя стабильная,
   а для Forge — Recommended/Latest из официального репозитория.
3. Нажмите **Установить**. Лаунчер скачает Java, клиент, библиотеки и ресурсы.
4. Нажмите **Запустить**.
5. Откройте карточку инстанса, чтобы посмотреть установку, моды, ресурспаки,
   шейдеры, конфигурации и логи. Там же меняются ОЗУ и дополнительные
   JVM-аргументы.
6. Вкладка **Modrinth** ставит моды, модпаки, ресурспаки и шейдеры в выбранный
   инстанс; вкладка **NEXUS Workspace** подключается к каталогу опубликованных
   сборок по логину/паролю или готовому токену.
7. Вкладка **Серверы** создаёт локальный сервер, устанавливает ядро и Java,
   запускает его и открывает мониторинг, консоль, файлы, Modrinth и резервные
   копии мира.
8. Перед первым запуском сервера примите EULA в интерфейсе. Для подключения
   оффлайн-профилем переключите `online-mode=false` в `server.properties`.
9. В **Настройках** можно включить закрытие лаунчера после запуска игры, выбрать
   тему и посмотреть установленные Mojang/Adoptium Java Runtime.

При повторной установке существующие корректные файлы не скачиваются заново;
повреждённые файлы заменяются. Кнопка **Проверить / восстановить** выполняет
ту же проверку целостности.

### Где хранятся данные

По умолчанию `%APPDATA%\NexusMC`:

```text
%APPDATA%\NexusMC\
  config.json           # никнейм, тема, каталоги инстансов и серверов
  classic-background\   # пользовательский фон Classic (media-*)
  cache\                # кэш метаданных, списков сборок и Modrinth
    loaders\            # проверенные по SHA-1/SHA-256 установщики Forge/NeoForge
    modrinth\           # кэш каталога и метаданных Modrinth
  logs\nexusmc.log      # общий лог лаунчера
  runtimes\             # общие Mojang Java Runtime и Eclipse Temurin (Adoptium)
  webview\              # профиль WebView2
  workspace-token.bin   # токен NEXUS Workspace, зашифрован Windows DPAPI
  instances\
    My Instance\
      instance.json
      workspace.json    # релиз NEXUS и перечень управляемых файлов
      workspace-txn.json # только на время обновления; журнал отката
      backups\workspace\ # резервные копии заменённых управляемых файлов
      game\             # cwd игры: mods, resourcepacks, shaderpacks, saves,
                        # options.txt, config, logs
      data\
        .installed      # маркер успешной установки
        assets\
        launcher_profiles.json  # требование установщика Forge/NeoForge
        libraries\
        loader\         # legacy-архивы Forge (только для очень старых версий)
        logging\
        modrinth\       # installed.json и кэш локальных файлов
        natives\
        versions\
      logs\game-process.log
  servers\
    My Server\
      server.json
      .server-installed.json
      server.jar
      eula.txt
      server.properties
      mods\
      plugins\
      config\
      libraries\
      logs\
      backups\world-*.zip
      nexus-modrinth.json # установленный серверный контент
      world\              # мир и датапаки
```

Java Runtime — инструмент лаунчера, поэтому он общий для всех инстансов и
серверов. Сетевой кэш метаданных и проверенные установщики загрузчиков также
общие. Все игровые файлы конкретного инстанса лежат только в его каталоге,
включая библиотеки и ресурсы: файлы между инстансами не пересекаются.
Установщик Forge/NeoForge всегда запускается с целевым каталогом инстанса и не
пишет в общий `.minecraft`. Обратная сторона — каждый инстанс занимает
собственное место за ресурсы (обычно 400–800 МБ для современных версий).
Серверы полностью независимы от клиентских инстансов и друг от друга.

Каталог данных можно переопределить переменной `NEXUSMC_HOME`. Каталоги
инстансов и серверов настраиваются в `config.json` (`instances_dir` и
`servers_dir`); при их смене существующие данные не переносятся автоматически.

## Архитектура

| Модуль             | Ответственность                                                                        |
| ------------------ | -------------------------------------------------------------------------------------- |
| `minecraft_core`   | Метаданные Mojang, правила ОС/аргументов, слияние `inheritsFrom`, установка            |
| `fabric_installer` | Fabric Meta API, проверка совместимости, профиль загрузчика                            |
| `loader_catalog`   | Forge/NeoForge: Maven-метаданные, установщики, legacy-профили и патч клиента           |
| `java_manager`     | Выбор и установка Mojang Java Runtime, проверка запуска `java -version`                |
| `quilt_installer`  | Quilt Meta API, проверка совместимости, профиль загрузчика                             |
| `modrinth`         | Каталог Modrinth, фильтры, зависимости, `.mrpack`, установка и обновления               |
| `workspace`        | NEXUS Launcher API, манифест, managed-файлы, резервные копии и откат                   |
| `server`           | Ядра серверов, Adoptium Java, процесс, консоль, метрики, файлы и серверный Modrinth     |
| `instance_manager` | Изолированные каталоги, CRUD, безопасные имена, переписывание путей при переименовании |
| `downloader`       | Асинхронные загрузки, `Range`, retry, хэши, атомарная публикация файлов                |
| `metadata`         | TTL-кэш и повторное использование метаданных                                           |
| `launcher`         | Сборка classpath/JVM/game-аргументов, offline UUID, запуск процесса                    |
| `ui`               | WebView2-окно, JSON IPC, темы Classic/Neon и HTML/CSS/JavaScript-интерфейс             |
| `headless`         | Диагностические CLI-команды и запуск GUI                                               |

Установка выполняется в фоне через Tokio runtime. Интерфейс не хранит состояние
лаунчера: JavaScript отправляет команды через `window.ipc.postMessage`, отдельный
backend-поток выполняет их через существующие модули и присылает полное состояние
UI. Сетевые загрузки ограничены по параллелизму, а прогресс агрегируется по
файлам и байтам.

### Интерфейс и IPC

Разметка, стили и клиентская логика находятся в `src/ui/index.html` и встроены в
исполняемый файл. Модуль Neon-фона (`neon_background.js`), его параметры
(`neon_config.js`) и Three.js r160 с нужными addons также упакованы в бинарник,
поэтому 3D-сцена не требует сети или внешних файлов.

IPC-команды сгруппированы по разделам:

- лаунчер и инстансы: `bootstrap`, `refresh_instances`, `select_instance`,
  `create_instance`, `rename_instance`, `delete_instance`, `install_instance`,
  `launch_instance`, `stop_instance`, `instance_details`, `instance_components`,
  `instance_component_lookup`, `instance_component_delete`,
  `instance_component_open`, `instance_configs`, `instance_config_read`,
  `instance_config_write`, `instance_config_delete`, `instance_logs`,
  `save_instance_settings`, `save_settings`, `set_ui_theme`,
  `classic_background_set`, `classic_background_clear`, `complete_welcome`,
  `open_path`, `open_url`, `clear_activity`, `clear_finished_operations`;
- метаданные: `versions`, `loader_builds`, `loader_availability`;
- Modrinth: `modrinth_tags`, `modrinth_search`, `modrinth_project`,
  `modrinth_projects`, `modrinth_dependencies`, `modrinth_install`,
  `modrinth_quick_install`, `modrinth_updates`, `modrinth_installed`,
  `modrinth_uninstall`;
- NEXUS Workspace: `workspace_connect`, `workspace_disconnect`,
  `workspace_catalog`, `workspace_details`, `workspace_icon`,
  `workspace_install`, `workspace_update`;
- серверы: `server_*` — жизненный цикл, консоль, файлы, EULA, резервные копии,
  версии ядер, установка и серверный Modrinth.

Долгие операции выполняются асинхронно; прогресс установки приходит отдельными
событиями состояния. Данные WebView2 хранятся в `<каталог данных>\webview`.

Установки можно запускать параллельно для разных инстансов. Глобальный виджет
задач в правом верхнем углу показывает активные и завершённые операции с
прогрессом и этапом, а уведомления собираются в истории, которую открывает
кнопка-колокольчик в header (между обновлением и «Последними действиями»);
новые уведомления всплывают панелью в правом нижнем углу. Полная история
действий доступна на отдельной вкладке «Последние действия» с кнопкой в header.
Сворачивание виджетов не прерывает загрузки: состояние операций остаётся в
Rust-backend.

### Поддерживаемые метаданные

- Mojang Version Manifest v2 и JSON конкретной версии.
- Mojang Java Runtime Manifest.
- Mojang libraries и resources.
- Fabric Meta loader versions, installer versions и profile JSON.
- Quilt Meta loader versions и profile JSON.
- Forge `maven-metadata.xml`, `promotions_slim.json` и официальные установщики
  (`version.json` + processors), а также legacy `install_profile.json`/`versionInfo`
  и архивы `-universal.zip`/`-client.zip`.
- NeoForge `maven-metadata.xml` (включая `net.neoforged:forge` для 1.20.1),
  официальные установщики и четырёхчастную схему нумерации 2026+.
- Paper Fill v3 (сборки и downloads) и Purpur API v2.
- Adoptium API v3: список Eclipse Temurin JRE и официальные архивы.
- Modrinth API v2: поиск, проекты, версии, теги, хэши и индексы `.mrpack`.
- NEXUS Workspace Launcher API: каталог, манифесты релизов и артефакты.
- Старый формат `minecraftArguments`, современные `arguments.game`/`arguments.jvm`,
  правила `os`/`features`, classifiers и legacy/virtual assets.
- Fabric-профили с top-level SHA-1/SHA-256 и Maven URL без `downloads`-объектов.

### Offline-идентичность

UUID вычисляется стандартным способом из `OfflinePlayer:<nickname>` (MD5 с
RFC 4122 version/variant bits). В качестве access token используется `0`.
Серверы с проверкой лицензии закономерно отклонят такой профиль.

## Диагностика

Для диагностики доступны CLI-команды (через `cargo run` или
`target\release\nexus-mc.exe` с теми же аргументами):

```powershell
cargo run -- --list
cargo run -- --loader-versions --loader forge --mc 26.3
cargo run -- --loader-versions --loader neoforge --mc 1.21.1 --refresh
cargo run -- --install --instance Test --mc 26.3 --loader neoforge --loader-version 26.3.0.118
cargo run -- --install --instance Old --mc 1.0 --loader vanilla --launch
cargo run -- --run --instance Test --wait 60
cargo run -- --root D:\NexusTest --install --instance Test --mc 1.21.4 --loader vanilla
```

В `--install` параметр `--loader` принимает `vanilla`, `fabric`, `forge`,
`neoforge` и `quilt`; `--loader-versions` поддерживает Forge и NeoForge.
`--loader-version` закрепляет конкретную сборку загрузчика. `--run` запускает
уже установленный инстанс, `--wait` ограничивает время ожидания и завершает
процесс (удобно для автоматических проверок). `--launch` устанавливает инстанс
(или проверяет файлы), запускает игру и ждёт её завершения. В release-сборке окно
консоли скрыто; основной журнал пишется в `logs\nexusmc.log`, лог вывода игры —
в `<instance>\logs\game-process.log`.

Серверная диагностика вынесена в отдельный консольный бинарник `server_tool`
(устанавливается вместе с лаунчером); примеры команд приведены в разделе
«Локальные серверы».

## Тестирование

```powershell
cargo test --all-targets
cargo check --all-targets
cargo build --release
```

Покрыты unit-тестами: offline UUID, правила ОС/features, слияние версий,
Maven-пути, фильтрация чужой архитектуры, проверка SHA-1 asset-хэшей, строгие
имена инстансов, переписывание путей маркера при переименовании, возобновление
HTTP-загрузки через `Range`, конфигурация и разбор аргументов. Для загрузчиков
дополнительно покрыты: разбор Maven-метаданных, разбор версий Forge (включая
повторяющийся суффикс 1.7.10), сопоставление нумерации NeoForge для старых,
новых и snapshot-схем, сортировка сборок, выбор Recommended/Latest, проверка
безопасных имён артефактов и слияние legacy-архива Forge с клиентом.

Для Modrinth покрыты: фильтры и facets, точный подбор версий по
`game_versions`/`loaders`/`environment`, граф зависимостей, безопасные имена и
пути `.mrpack`, установка и удаление, манифест управляемых файлов, распознавание
локальных файлов по SHA-1 и проверка обновлений.

Для локальных серверов проверяются: выбор и валидация версий ядер, безопасный
файловый менеджер (traversal, абсолютные пути, устройства, reparse-точки),
`server.properties`/EULA, резервная копия мира в ZIP, разбор консоли и TPS/MSPT,
ограниченный буфер терминала, VarInt и Server List Ping, жизненный цикл
серверов, facets серверного Modrinth и безопасные имена файлов.

Для NEXUS Workspace автоматически проверяются: разбор каталога и манифеста,
Bearer-токен и scope-ошибки, строгие пути и коллизии без учёта регистра,
установка required/optional файлов во вложенные каталоги, проверка размера и
SHA-256, пропуск необязательного файла при ошибке, сохранение чужих
пользовательских файлов, резервные копии и удаление устаревших управляемых
файлов, а также откат незавершённого обновления из журнала.

Ручной сквозной прогон (Windows 11 x64, реальная сеть):

- Minecraft 1.20.1 Forge 47.4.28 — официальный установщик, Java 17, assets 5,
  запуск до главного меню.
- Minecraft 1.21.1 NeoForge 21.1.268 — Java 21, 47 библиотек, запуск до меню.
- Minecraft 26.3 Forge 66.1.9 и NeoForge 26.3.0.118 — новые схемы нумерации,
  Java из манифеста Mojang, запуск до меню.
- Minecraft 1.20.1 NeoForge legacy (`net.neoforged:forge` 47.1.106) — установка
  и запуск.
- Minecraft 1.12.2 Forge 14.23.5.2860 — современный установщик с processors,
  Java 8, запуск (FML загрузил 4 мода).
- Minecraft 1.7.10 Forge 10.13.4.1614 — legacy `versionInfo`, извлечение
  universal JAR, Java 8, запуск.
- Minecraft 1.8.9 Forge 11.15.1.2318 — legacy `versionInfo`, извлечение
  universal JAR, Java 8, FML загрузил 3 мода, запуск до меню.
- Minecraft 1.5.1 Forge 7.7.2.682 — pre-installer `universal.zip`, объединение
  классов в клиентский JAR; установка проходит. Запуск именно этой сборки
  упирается в устаревшие загрузки самого FML 2013 года (см. «Ограничения»).
- Minecraft 1.21.1 Vanilla и Fabric 0.20.1 — регрессия существующего механизма,
  запуск до меню.
- Переименование установленного инстанса с обновлением абсолютных путей маркера.
- Возобновление недокачанного файла через локальный HTTP-сервер с `Range`.
- Каталог с пробелами и кириллицей (`test data\instances\Мой Мир`) и запуск игры
  из него.

## Ограничения

- Только Windows x64.
- Только offline-профиль; Microsoft OAuth, лицензионные серверы, Realms,
  скины Mojang и синхронизация аккаунта отсутствуют. Современные версии игры
  могут писать в лог ошибки `401` при фоновых запросах Mojang/Realms — это
  ожидаемо для offline-профиля и не мешает локальной игре.
- Каталог Modrinth ставит только проекты, опубликованные в Modrinth. Моды,
  плагины и другие файлы вне каталога можно добавить вручную в `game/mods`,
  `game/resourcepacks`, `game/shaderpacks` или соответствующую папку сервера.
- Локальный сервер создаётся с `online-mode=true`; для подключения
  оффлайн-профилем параметр нужно переключить вручную (см. «Локальные серверы»).
- Forge 1.1–1.6.4 устанавливается из официальных архивов, но их FML при первом
  запуске сама скачивает `bcprov`, `scala-library` и `deobfuscation_data_<mc>.zip`
  с `files.minecraftforge.net`, который сегодня отдаёт ошибку вместо файлов.
  Лаунчер не подменяет эти файлы сторонними копиями; начиная с Forge 1.7.10
  такие загрузки не нужны. Для 1.5.x архивные копии официальных файлов ещё
  существуют в Wayback Machine, но их автоматическая загрузка в лаунчер не
  встроена.
- Лаунчер не обновляет сам себя.
- При смене каталогов инстансов или серверов существующие данные не переносятся
  автоматически.
- Каждый инстанс хранит собственные ресурсы и библиотеки, поэтому занимает
  больше места, чем лаунчеры с общим asset-хранилищем.

## Источники

- https://piston-meta.mojang.com/mc/game/version_manifest_v2.json
- https://piston-meta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json
- https://libraries.minecraft.net/
- https://resources.download.minecraft.net/
- https://meta.fabricmc.net/v2/versions/loader/{game-version}
- https://meta.fabricmc.net/v2/versions/loader/{game-version}/{loader-version}/profile/json
- https://meta.fabricmc.net/v2/versions/installer
- https://meta.quiltmc.org/v3/versions/loader/{game-version}
- https://maven.minecraftforge.net/net/minecraftforge/forge/maven-metadata.xml
- https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json
- https://maven.minecraftforge.net/net/minecraftforge/forge/{version}/forge-{version}-installer.jar
- https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml
- https://maven.neoforged.net/releases/net/neoforged/forge/maven-metadata.xml
- https://maven.neoforged.net/releases/net/neoforged/neoforge/{version}/neoforge-{version}-installer.jar
- https://fill.papermc.io/v3/projects/paper/versions/{mc_version}/builds
- https://api.purpurmc.org/v2/purpur/{mc_version}
- https://api.adoptium.net/v3/assets/latest/{java_major}/hotspot (Windows x64, JRE, Eclipse Temurin)
- https://api.modrinth.com/v2/search
- https://api.modrinth.com/v2/project/{id}
- https://api.modrinth.com/v2/project/{id}/version
- https://api.modrinth.com/v2/version/{version_id}
- https://api.modrinth.com/v2/tag/{category,loader,game_version,project_type,side_type,license}
- https://cdn.modrinth.com/ (только прямые URL, возвращённые API)
- NEXUS Workspace Launcher API (`/api/v1/launcher/*` на настроенном сервере)

Сторонние зеркала игровых файлов не используются. Minecraft является торговой
маркой Mojang Studios; проект не связан с Mojang, Microsoft, Forge, NeoForged,
PaperMC, PurpurMC, QuiltMC, FabricMC, Modrinth или Adoptium.

## Лицензия

MIT. См. [LICENSE](LICENSE).
