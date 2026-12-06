# Проектный контекст screen_fix

screen_fix — приложение на Rust для сбора данных о работе за компьютером для обучения ИИ-агентов. Целевая среда — пользовательский сеанс Windows 10/11. Пользователь работает в Photoshop, After Effects, CAD, Blender или другом профессиональном приложении. Рекордер непрерывно записывает экран, фиксирует действия пользователя и активные окна. M1 selects native before/after or settled observations for eligible triggers and keeps their available context, including click coordinates and permitted clipboard evidence when the contributor opts in.

Начинай с `/screen_fix/doc/target.txt`. Прочитай относящиеся к задаче документы и применимые `AGENTS.md`, если они есть в рабочей базе. Конкретное поручение и рабочую базу пользователь задаёт отдельно. Прямые актуальные указания пользователя имеют приоритет. При расхождении цели, требований, архитектуры и кода установи источник расхождения. Если исправление требует поменять утверждённый дизайн или наблюдаемое поведение, опиши конфликт и согласуй изменение.

For current M1 work, read the [Windows technical specification](<Intercall Recorder technical spec v1 Windows.pdf>) with the accepted amendments in the [M1 specification addendum](SCREEN_FIX_M1_SPEC_ADDENDUM.md). Use the [architecture](SCREEN_FIX_M1_ARCHITECTURE_ADDENDUM.md) and [algorithms](SCREEN_FIX_M1_ALGORITHMS_ADDENDUM.md) for implementation details. The [elevated capture specification addendum](SCREEN_FIX_ELEVATED_COMPONENT_SPEC_ADDENDUM.md) defines the scoped foreground exception.

M1 maintains the timeline through admitted capture, pauses, source changes and explicit gaps. Native stills are selected for eligible triggers under the algorithms addendum. Clipboard collection is opt-in.

## Захват и контракт данных

- Maintain capture during admitted intervals and retain pauses, blind spans and gaps on the common timeline. Собирай события клавиатуры и мыши, сведения об активных окнах и доступный контекст отдельно от видеопотока. Привязывай кадры и события к общей монотонной шкале времени. Для сопоставления учитывай время захвата кадра и время регистрации события.
- Определи в контракте, какие события получают состояния «до» и «после», как выбираются кадры и как обрабатываются задержанная отрисовка, перетаскивание и границы сессии. Различай первый кадр после ввода и кадр, показывающий результат действия.
- Сохраняй наблюдённые данные отдельно от выведенных интерпретаций. Например, изменение буфера обмена фиксируй как изменение буфера. Подтверждение вставки требует отдельного источника. OCR, дерево доступности и интеграции с приложениями добавляй по отдельному требованию.
- Учитывай несколько мониторов, DPI, смену активного окна и доступность данных на поддерживаемых версиях Windows. Различай отсутствующие метаданные, недоступный захват и потерю данных. Явно фиксируй пропуски и границы частичных записей.
- Собирай данные в рамках явно запущенной пользователем сессии с видимым статусом и возможностью остановки. Объём сбора содержимого буфера обмена, правила исключения чувствительных данных, сроки хранения и экспорт определяй в контракте.

## Rust и границы владения

- Используй идиоматичный Rust, предметные типы и типизированные ошибки. Держи внутренние типы и методы закрытыми. Делай минимальное изменение, которое полностью решает задачу через штатные точки входа.
- Если реализация уже есть, перед правкой сверь прежний алгоритм, утверждённое требование, текущий путь и его потребителей. Сохраняй пригодные алгоритмы, режимы и контракты. Меняй их ради согласованной функциональности, доказанного дефекта или обоснованного улучшения. Избегай хардкода, временных обходов и дублирования правил. Учитывай точки входа, зависящие от Cargo features.
- У каждого изменяемого состояния и живого IO-объекта один предметный владелец. Он управляет жизненным циклом захвата, подписки на события, кодировщика, файла или рабочего потока в пределах своей ответственности. Между подсистемами передавай запросы, данные и результаты значениями. Передача endpoint допустима при полном переносе владения. Общий доступ к неизменяемым данным используй там, где есть конкретная польза.
- Изолируй Windows API в платформенном слое. Если FFI требует `unsafe`, ограничь его минимальной обёрткой с явными инвариантами безопасности. Избегай глобального изменяемого состояния и общего доступа к внутренностям подсистем.
- Сохраняй смысл ошибок и согласованность записи при остановке, повторном запуске, поздних событиях и частичных сбоях. Для очередей на пути захвата определи границы и поведение при перегрузке. Завершай сессию так, чтобы можно было определить, какие данные сохранены и где запись прервалась.

## Проверка и сохранение

- Читай и пиши файлы прямыми последовательными операциями по одному файлу. При статической проверке прослеживай фактический путь от захвата до сохранённых кадров и событий.
- Разделяй статическую проверку, компиляцию и исполнение. Без отдельного разрешения не запускай сборку, typecheck, formatter, тесты или приложение. При изменениях API сохраняй исходные инварианты существующих тестов.
- Сохраняй результаты в соответствующем разделе `/screen_fix`, документацию — в `/screen_fix/doc`. При упаковке выставляй актуальные метки времени всем записям, указывай единую часовую зону, учитывай точность ZIP и проверяй метаданные архива.


## Historical continuation point — 2026-12-04

Live correction and E1–E5 event/deadline scheduling are implemented and independently
reviewed. The user's 02:41 Windows matrix passed 31 stages; the latest supplied recording
completed and validated. See SCREEN_FIX_VALIDATION_20261204.md for scope and remaining
limits. C1.1 explicitly accepts the existing older permitted ordinary seen frame across a
foreground exclusion gap; preserve its original source time and authorization. Source age
in publication_delay is not PNG-worker latency. No selector change is required. This
snapshot changes documentation only; the original PDF and tested Rust code are unchanged.

## Historical algorithm continuation point — 2026-12-05

Algorithm remediation started from full r8 (SHA-256
`0a22d411b7f0eff249cabdb9af28d62e07ff779e4f0d0e70d14f47705b58944b`).
P0–P7 implementation and integration are independently statically accepted. See SCREEN_FIX_ALGORITHM_RESULT_20261205.md and the single
`fixes/SCREEN_FIX_ALGORITHM_STATE_20261205.md` for current acceptance and archives.
F01–F04 and F06 have local implementations; F05 external-verifier timing storage
and F07 diagnostic-sink redesign are explicitly deferred with reopening criteria.
All raw evidence, privacy predicates, bounded ownership, ROOT durability and full
sealed validation remain required. Do not apply earlier WIP after final delivery.

The supplied r8 Windows matrix passed 32 stages, zero failures/skips/warnings;
core passed 277/287 tests without/with dev-log. This evidence qualifies r8 only.
The user explicitly prohibits compilation, typecheck, formatter, tests, application
and benchmark execution for this work. New code was reviewed statically and checks
were authored, not run; no measured speedup or real-recording resolution is claimed.
The execution prohibition is not a request for permission or an implementation blocker.
Existing archive metadata rules above still apply.


## Historical continuation point — 2026-12-06: first diagnostic workload

The exact base is `screen_fix_test_contracts_full_20261206.zip`, SHA-256
`92da434dce510d669e8be17975841a075107db555b22d5fafff01c1ccc64170e`.
The current request is instrumentation and reproducible before/after measurement,
not an algorithm fix. See `SCREEN_FIX_STALL_MEASUREMENTS_20261206.md` for bounded
registration/correction stages, maximum-call intervals and the two manual real-owner
fixtures. The latest late-event/catalog test-contract corrections remain intact.
No build, formatter, typecheck, test, application or benchmark has been run for
this delivery. Static review cannot establish Windows compilation or runtime
success. Next: user executes the documented baseline workload and retains native
logs/metrics; any subsequent optimization must keep exactly this workload for
comparison and preserve atomic transfer, data guarantees and final validation.


## Current continuation point — 2026-12-06: r2 measurement corrections

The exact r2 base is `screen_fix_stall_diagnostics_full_20261206.zip`, SHA-256
`e2df1d1883e2b32b3b483a0053a9398694b912bf9824449cc9c78e5c9bb84b7e`.
The supplied `event-pipeline-20261206-030944.log` reports 35 stages, zero failures
and skips, RESULT PASS, with source fingerprint
`43454f910d938355715b4793a253ec04cd0900102ea7fa2aed36e23e5a4da69f`.
That result does not validate the r2 changes, which remain unexecuted.

R2 keeps the production algorithm unchanged. It removes meaningless synthetic
PNG source-age samples, preserves total metrics while adding initial/update/
steady phase aggregates, splits existing JSON IO timings, and adds a scheduled
real VideoFeed/native PNG/live-correction/registration fixture. The joint case
uses real capture-side queue pressure but excludes WGC acquisition, Video::run,
MFT, verifier and final video-slot decisions. Actual volume paths are logged;
manual fixtures accept SCREEN_FIX_PERF_ROOT for same-volume before/after runs.
See SCREEN_FIX_STALL_MEASUREMENTS_20261206.md for commands and precise boundaries.
No build, check, formatter, test, application or benchmark was run for r2. Next:
run the revised Windows workload on the same volume as the recording, retain
native logs and metrics, and only then compare an explicitly authorized
algorithm correction against this same workload. Full final validation remains
mandatory; instrumentation does not replace privacy or durability guarantees.

## Documentation consolidation — 2026-12-06

Use SCREEN_FIX_ARCHITECTURE.md as the consolidated current architecture for the R2
source baseline. README and algorithm §10.2 now describe strict Stop package gates
and separate normal closure from active repair. Original PDF and all production/test
sources remain unchanged. This documentation update supplies no new execution evidence.

## Current continuation — R3 joint contract diagnostics, 2026-12-06

The 12:51 R2 user run passed 35/36 stages; joint coverage failed before summaries.
R3 preserves production code and corrects only the test schedule/diagnostic ordering.
See SCREEN_FIX_STALL_MEASUREMENTS_20261206.md, R3 section, for workload contracts,
limitations and log fields. R3 remains unexecuted. Apply the R3 cumulative delta to
the exact R2 full archive; it includes the documentation consolidation of this date.

## Current continuation — R4 compile fix and coverage summary, 2026-12-06

R3 did not compile with dev-log tests (E0509 moving a field from a Drop-bearing
Default temporary). R4 fixes initialization and distinguishes blocked discovery
groups from intentionally skipped tests in runner output. R3 joint diagnostics
remain runtime-unverified. Production algorithms and the original PDF are unchanged.
The R4 incremental delta applies to the exact full R3 archive. No build/test execution
was performed for R4. See the R4 measurement-document section for precise run evidence.
