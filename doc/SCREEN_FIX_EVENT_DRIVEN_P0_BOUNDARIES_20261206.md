# P0: границы миграции по фактическому R4

Дата: 2026-12-06. Редакция: 4. Статус: P0 статически принят овнерами пункта и плана; следующий этап P2.
База: `screen_fix_joint_diagnostics_full_r4_20261206.zip`, SHA256
`5741f489992eefa9290af8bb0fc2caaa5570ac402de95e1033358b66135150ce`.
Цель: architecture revision 6, migration plan revision 3. Организация: актуальный tree v8,
овнер проверяет результат; отдельного критика нет. Историческая фраза о critic в плане
не меняет актуальную организацию. Эта доработка меняет только документацию. Production-код, зависимости и PDF не изменены;
отдельно принятые статически P1 test-only изменения сохранены в рабочей копии.
Никакие сборки, форматирование, тесты или приложение не запускались.
Пути ниже относительно проекта; номера строк относятся к неизменённому R4.

## 1. Подтверждённая трасса видео

`monitor.rs` передаёт Observation в `video.rs` через очередь 2. GPU/native ресурс остаётся
в существующей оболочке владения; вытеснение оболочки не разрешает освобождать нативный
ресурс на произвольном потоке. Существующий `wgc/returns.rs::Lease::drop` возвращает его
в заранее зарезервированную ячейку, return owner закрывает ресурс. Эта ячейка — ресурсный
permit, а не новая очередь событий: удалять её ради механической замены mutex нельзя.

`video.rs` сохраняет старые sampling/slots, actual timing, segment finalization. Очереди
part->verifier и verdict->video имеют по 2 элемента. `apply_verdict` около 1380 сначала
вызывает `live.register_video(summary,index,grace)`, только затем `resolve_all(index)`.
Поэтому готовый verified segment ещё не означает, что все его frames rows находятся в
общем журнале. `publish_resolved` около 1510 сейчас возвращает Full-строку в staged; это
поведение нужно удалить при включении согласованного drop-oldest, не переносить скрыто.

`video/frames.rs::Merge` сохраняет порядок `(recv_t_us,monitor,slot)`. Это порядок записи
контрактного журнала, не приоритет транспортного канала. Lane marks описывают произведённые
и переданные в lane строки. `Merge::released` означает передачу в ingress. Ни одно из этих
состояний само по себе не означает успешную запись или flush.

`Frames::request_flush(last)` -> `Merge::flush` (320) ждёт released >= last, затем удаляет
запрос уже при успешном enqueue flush. `package/journal.rs::try_flush` (578) возвращает
`FlushRequest::Queued(receiver)`. Только успешный результат этого receiver после
`Entry::Flush(Buffered)` удостоверяет завершившийся `BufWriter.flush`. Data confirmation
в `drain` происходит до этого flush. `Os` дополнительно вызывает sync_all; для readable
prefix он не требуется. Нынешний frame endpoint не сохраняет результат flush.

Следовательно, P2 обязан локально сохранить результат операции и привязать readable prefix
к реально обработанным строкам. Enqueue, вытеснение или отсутствие строки нельзя засчитать
как handled. После перехода на lossy transport прежний lossless `VerifiedIngress` больше
не является доказательством. Один последний RowKey без знания потерь не доказывает обработку всех producer/lane/writer очередей.
Положительная проверка полного bounded index уточнена ниже в §5.
Новый ACK/retry-протокол этим документом не предлагается и не разрешается.

Нынешний `live_repair/bundles.rs::register_video` переносит уже verified media в приватную
version0, пишет frames, CURRENT, DEPENDENCY, READY и registration. `process_one` читает эти
файлы, вызывает существующие `repair::stage_video`/`stage_frames`, заменяет CURRENT.
`bundles::install` после завершения потоков возвращает canonical media и переписывает frames.
Это не пригодная без изменений live-install схема новой архитектуры.

Сохраняются `repair::stage_run`, `publish_run`, `repair_video` decoder/encoder, проверка
фактического container timing, интервальные predicates. Требуемый новый порядок размещения
уже утверждён: verified canonical media с непересекающимися ID -> замена АКТУАЛЬНОГО frames
с новым хвостом единственным journal owner -> удаление obsolete media. Codec не удерживает
writer. `repair::install` (547) — существующий источник порядка media/journals/cleanup,
а не повод вводить общий commit-протокол. Финальные `package/verify` и Complete-last сохраняются.

## 2. Подтверждённая трасса PNG и недостающие факты

`stills/work.rs` переиспользует выбранный native frame/readback; `readback::Budget` и CPU
pool ограничивают память. `still_png::Inbox::request` (154) сейчас меняет общую очередь
и выбирает жертву по приоритету. Новый транспорт FIFO/drop-oldest заменяет транспортную
часть; IMG-3/IMG-7 и общий GPU/RAM бюджет остаются решениями владельца.

`still_png::save` проверяет разрешение, вычисляет digest, переиспользует существующий PNG
либо пишет `png.pending`, завершает encoder, sync, повторно проверяет разрешение и делает
move_new в canonical PNG. После публикации повторная проверка может удалить файл; неудача
удаления отмечается отдельно. Затем Outcome::Saved поступает Ticket, и только позднее
stills owner создаёт логическую строку. «PNG без итоговой записи» означает опубликованный
файл до/без still-row, а не только GPU/readback. Ticket drop отменяет незавершённую работу.

### B1: факты PNG; разрешено сохранять во временном журнале provenance опубликованного PNG

`package/manifest.rs::ImageFile` (322) содержит только file,bytes,width,height.
`repair.rs::ImageProvenance` (595) требует file и:
- ordinary: frame id, admission, capture bounds; generation проверяется при parsing;
- elevated: published=true/false.

`still_png::prove_publication` (699) — единственный текущий долговременный источник этих
фактов для файла без still-row. Он пишет `raw/image_provenance.jsonl` с sync_all каждой
строки. `repair::image_provenance` (629) защищает digest при successful elevated publication,
но не при elevated intent. `ImageDecisions` объединяет allowed/revoked uses: allowed use
защищает общий digest. Это поведение не заменяется проверкой имени файла.

Контрпример для удаления доказательства: в обеих историях есть одинаковый canonical PNG
D, одинаковый ImageFile и ordinary still-row D, которая позднее отозвана. В истории A есть
successful elevated reuse D, но его requesting still-row потеряна. В истории B такой
successful elevated reuse нет (либо elevated intent завершился неуспешно). Required records
и inventory одинаковы; дополнительные operation counters не устанавливают source/use D.
Старый reducer в A обязан оставить D, в B может удалить после отзыва последнего ordinary
use. Нынешний required format не различает A/B; sidecar различает. Это статический
контрпример входов reducer, не выполненный runtime-тест.

Bounded unfinished-job state покрывает только незавершённую публикацию. Уже завершённые
unreferenced PNG могут накапливаться всю запись; хранить их provenance в неограниченной RAM
противоречит плану. Нельзя объявить raw/image_provenance required только по имени raw/:
JOURNAL_SCHEMA §9 прямо называет его internal completion evidence.

B1 разрешён последующим явным решением пользователя: сохранять нужный существующий
image_provenance как TEMP до завершения приложения. Ни required output schema, ни shared
PNG semantics не меняются. Не удалять journal на каждом Stop/correction, пока он нужен.
Это точечное исключение, не разрешение STATE/DEPENDENCY/link DB или нового hidden stream.

### B2: исходная история допуска; разрешены существующие временные журналы

`windows.rs:315` создаёт `raw/approval_native.jsonl` ещё до admission. `revocation/raw.rs`
хранит QPC подключения наблюдателя, исходный QPC получения, монотонный QPC журнала, Transition source_tick/anchor/bounds, Snapshot bracket
read.before/read.after + admission/permission/generation, Loss, Barrier. `Raw::normalize`
превращает их в текущую семантику Observation, не выдумывая точность.
`FramePolicy::publish_read` (`context/frame_policy.rs:265`) сохраняет каждый read, включая
stable grant; позднее событие может потребовать эти границы. `context.rs:925–950` пишет
только прошедшие proof/window/filter события. Наличие context window rows не доказывает
наличия каждого approval Snapshot/Barrier. `repair::finish_recording` нормализует sealed
историю в `raw/approval_evidence.jsonl` (480) и сравнивает решения с предварительной.

B2 разрешён: reuse approval_native/approval_evidence с прежними raw/normalization
семантиками как временных журналов до завершения приложения. Finalization сохраняет
accepted tail/seal/full verification; удаление лишь после завершения использующих их
owners/readers при cleanup приложения. Размер растёт с историей на диске; RAM bounded.

## 3. Файлы результата и временные файлы

| Путь | Основание/решение |
| --- | --- |
| manifest.json | PDF §15 data layout, REL-7; существующая M1 schema §2. Complete последним |
| raw/input.jsonl | PDF §6, §15; M1 journal schema; сохранить |
| raw/context.jsonl | PDF §7, §15; M1 journal schema; сохранить |
| raw/frames.jsonl | PDF VID-4/§4, §15; M1 schema §7, C6.3 fragments; сохранить |
| raw/stills.jsonl | PDF IMG-2/IMG-4/§5, §15; M1 schema; сохранить |
| raw/video/m{monitor}/seg_{segment:06}.mp4 | VID-7, §15; сохранить canonical segments |
| raw/images/{digest}.png | IMG-4, §15; сохранить с прежними shared-use правилами |
| raw/cursors/{digest}.png | CTX cursor requirement, §15; сохранить |
| raw/approval_native.jsonl, raw/approval_evidence.jsonl, raw/image_provenance.jsonl | existing TEMP evidence, явно разрешены до завершения приложения; не required result и не marker DB |
| diagnostic report/dev-log | Ранее явно запрошенная диагностика; не authoritative storage |

Это конкретный список текущего M1 ArtifactKind (`package.rs:82–136`), а не реализация
всего PDF. app_events/files/checksums/server-derived из общего PDF не создаются этой
миграцией, если их ещё нет в M1. Не расширять scope под видом чистки.

| Временный путь/тип | Размер, owner, жизнь и решение |
| --- | --- |
| active segment .part | Один активный segment на encoder/monitor; размер сегмента по существующему duration/codec limit; до finalize/Stop/failure. Принято VID-7; не держать whole segment RAM |
| repaired segment outputs | Один serial repair job (C6.5), разрешённые fragment outputs его одного исходного сегмента; до verify/install/cleanup. Принято; не хранить generations |
| corrected frames/stills JSONL | Один streamed replacement на фактическую операцию конкретного journal owner; размер текущего журнала, не ограничен длиной записи. Принято: иначе journal-sized RAM/сложное in-place редактирование; delete/replace на исходе операции |
| manifest temp | Размер manifest; один metadata owner; REL-7 требует flush и atomic replacement; сохранить |
| png.pending | Один PNG encoder, один файл активного job, размер compressed native image; удалить после move_new или failed encode. Рекомендация сохранить: input BGRA уже занимает budget, PNG buffer требует дополнительного image-sized allocation и учёта этого allocation на фоне 20 CPU image slots. В коде нет фиксированного малого max image: FrameExtent NonZeroU32, budget вычисляется от extent. Сохранить один streaming temp: дополнительный whole-PNG buffer увеличивает variable image memory и требует отдельного budgeting/error plumbing. Универсальный max не нужен и не заявляется; размер от реально принятого extent, см. architecture §2.1 |
| repair/frame-groups/source.jsonl, sorted runs, groups.idx | Сейчас whole-history projection/sort в repair_groups; не результат. Не оставлять автоматически. Для одного segment bounded group scan/reuse parser; final caller тоже адаптировать |
| mapping.idx/bin | Сейчас sparse seq*16 descriptor + fragments; заменить только текущим job mapping с явным bound по исходным rows/fragments. MAX_FRAGMENTS=4096 ограничивает fragments per mapping, не количество всех rows |
| history/domain/incremental spill/index/snapshot | Производные internal storage; default удалить. Нельзя просто заменить whole-history Vec. Точный lookup reuse разрешённые TEMP approval journals; derived marker/index storage удаляется |

Не обещать числовой максимум media bytes, если VBR/extent/время не дают такой гарантии.
Bounded concurrent jobs не равнозначны фиксированному числу байт всех файлов.

## 4. Судьба служебных фактов

| Механика R4 | Производитель/потребитель | Нужный факт и целевое место |
| --- | --- | --- |
| epochs, registration descriptors | live_repair create/register; bundles processing | Текущие epoch/admission/source уже required frame/still records + bounded active operation; отсутствие historical admission inputs связано B2 |
| CURRENT, READY, PROOF, DEPENDENCY | bundles register/process/install | Активная работа/verified result в owner; не disk commit/database. Ready не заменяется enqueue success |
| frame-links, epoch-video, dirty-video, pending/work | bundles/live repair scheduling | Полученное late event -> scan required frames -> bounded current segment; повторный проход допустим |
| withdrawn_frames | live_repair images, repair stage_video/image provenance | Corrected required row выражает withdrawal; ещё не опубликованный frame остаётся текущей операцией. Повторный reuse ранее withdrawn capture требует проверки существующего predicate, не удаления marker без замены |
| png-occurrences, epoch-png, digest-png, STATE, touched/dirty | images/occurrences ingest/evaluate/correct | Scan still file/seen_file, ordinary capture references и bounded unfinished operations. orphan successful-use читается из разрешённого TEMP provenance |
| ImageDecisions disk bits | repair stage_stills/image_provenance/unreferenced_inventory | Для одного digest потоковый поиск всех uses и старый OR reducer; не all-digest map. Цена дополнительных проходов допустима. B1 факты берутся из разрешённого TEMP журнала |
| raw normalized approval/snapshot indices | revocation History/Store | Повторное чтение existing TEMP approved-history evidence должно дать прежние intervals; B2 факты берутся из разрешённых TEMP журналов |
| private version copies/pending siblings | bundles, final repair | Сохранить только original valid media + replacement текущей операции; historical copies удалить после их consumers |

Ни один внутренний формат не удалён на P0. Удалять определения можно только после проверки
live и final callers; отсутствие использования в частично переключённом пути не доказательство.

## 5. Исследование прежней раздельной передачи: не целевая гарантия

Проверка `video/segment.rs::write` (86–104) даёт достаточный источник expected mappings:
после успешного mux.write каждый sample получает `row.verified(segment,index,pts,duration)`
и ровно одну запись в index. Capacity проверяется против `encoding.capacity.segment_pictures`.
`close(self,...)` потребляет segment, записывает последний pending picture (либо выводит
suppressed row отдельно), передаёт весь index в Verifying; после close этот segment больше
не принимает samples. `apply_verdict` уточняет actual timing именно в этом index.

Поэтому локальная адаптация внутри уже разрешённого current repair job возможна: пока
index ещё существует, использовать его existing identities (monitor/admission/slot,
segment/frame_in_segment) и source/timing поля для потоковой проверки flushed frames.
Наличие ВСЕХ ожидаемых old-mapping rows с совпадающими полями — положительное доказательство,
что они прошли producer/merge/writer. Не только count и не только last key. Дубликаты,
неполный набор или несовпадение timing не дают разрешения install. Nonencoded suppressed
row не содержит old media mapping; её учёт остаётся общей обязанностью journal/final check.

Рабочая память — index/ожидаемые флаги ОДНОЙ текущей repair operation, не набор всех
закрытых segments и не новая история. После install или terminal failure освободить.
Для следующей коррекции уже заменённого segment источник — текущие required fragment rows;
нельзя требовать восстановление удалённого исходного scalar mapping.

При missing identity дождаться можно только обычного прогресса существующих owners/flush,
а не повторной доставки вытесненной строки. Требуется terminal outcome вместо вечного ожидания. Проверка существующих
verifying abandonment/segment deadline, `WorkerSession::check_media_repair`, Stop deadline
и undelivered/final validation ниже показывает незакрытый случай. `controller/worker.rs::check_media_repair_state` (595–615) действительно прекращает
работу при attempt failure, неактивной фазе, Stop/suspend deadline или проблеме диска.
Но в продолжающейся Recording без этих условий он не вводит срок ожидания потерянной
строки. Это доказательство положительной полноты старого пути; его terminal gap нельзя переносить
в новую архитектуру. Последующее решение §9 исключает независимую потерю unpublished
data/rows, поэтому ожидание rows такого dropped bundle вообще не создаётся. Нельзя считать существующий
check_media_repair сам по себе гарантией отсутствия вечного pending и нельзя самовольно
добавить новый deadline/ACK. Это ограничение прежнего раздельного пути, не разрешение сохранять его в миграции.
Смена latest user delivery contract не разрешает объявить evicted row записанной.

## 6. Уточнение B2: пример влияющего snapshot

В `revocation/reconcile.rs::State::push_with_dependencies` сохраняется earliest qualifying
snapshot, а pending transition принимается при следующем source watermark за его bracket.
Статический пример для одного admission, одинакового allowed generation и permission,
покрывающего [0,21]: foreground T1=[10,11], snapshot S=[12,13], foreground T2=[15,16],
snapshot L=[20,21] (T1/T2 имеют eligibility Unknown, S/L — Allowed;
порядок source-time после сортировки, received revisions валидны).
С S при обработке T2 claim для T1 уже принимается, T1 становится Allowed. Без S при T2
T1 выводится Unknown: L после T2 подтверждает только T2. Даже одинаковый смысл текущего
grant не делает S лишним для исторического решения. Это не утверждение, что каждый
stable snapshot всегда необходим; критерий безопасного удаления snapshots ещё не выведен.
Пример прочитан по reducer, не выполнен. Required context schema сейчас не содержит
отдельного эквивалента каждого такого bracket. B2 теперь разрешён существующими TEMP журналами; пример объясняет необходимость фактов, не новую схему.

## 7. Маршруты: текущий транспорт и обязанности миграции

Столбец Capacity R4 показывает исходные размеры, а не целевые. По последнему решению
пользователя КАЖДЫЙ мигрируемый payload channel имеет capacity=10 пакетов, включая
important/request/result. Прежние числа jobs/slots у обработчиков и resource pool limits
не меняются и не умножаются на число каналов. Общая целевая семантика
мигрируемых payload channels: FIFO, Full вытесняет oldest и принимает new, счётчик drop
вне очереди, без возврата displaced caller, resend/ACK/ожидания места. Dropped payload
освобождает те же RAII leases/reservations; native affinity сохраняется существующей оболочкой.
Перенос работы владельцу не разрешает увеличивать его очередь без bound.

| Producer -> consumer / source | Capacity R4 | Payload, нынешнее завершение/ошибка; что проверить |
| --- | --- | --- |
| capture -> video (`video.rs:124`, monitor send) | 2 | Observation с frame leases; Full сейчас rejection, queue-pressure; release через существующий Drop |
| video -> capture reconfigure (`video.rs:125`, `monitor.rs:931`) | 1 + reply1 | Format/request, reply result; старый retry/wait не переносить в send; stale/disconnected/timeout остаются terminal outcomes |
| video -> capture probe (`video.rs:126`, capture_probe) | 1 + reply1 | Probe request; сейчас Full sleep/retry и recv_timeout; не гарантировать response при eviction |
| video -> verifier -> video (`video.rs:137`) | 2 / 2 | Part/claim и Verdict; hand_off ждёт allowance, abandoned part сохраняется unpublished; Full не становится successful verification |
| video -> per-monitor frames lane (`video/frames.rs:162`) | lane_rows(maxfps), существующий T-derived bound | Row/slots; Full возвращает staged; отменить resend, сохранить merge key и native release |
| lifecycle -> merge Opening (`frames.rs:167`) | 1 + ack1 | AdmissionBoundary; сейчас ack позволяет начать epoch; after migration отправка не доказывает activation; не оставлять зависимость на reliable ACK |
| frame merge/input/context/still owners -> journal (`journal.rs:727`) | input65536/8MiB, context8192/8MiB, frames8192/4MiB, stills8192/2MiB; +24 lifecycle entries кроме frames | JSON rows/byte credits; current lossledger/first cause/tally сохранить, counters eviction отличить от owner loss; no reserved priority in channel |
| ingress -> journal flush/closing/final rows (`journal.rs:578,728–729`) | entry queue; closing1/final1; flush result1 | Buffered/Os operation result, seal boundary/final health; no delivery guarantee; Complete нельзя авторизовать по send |
| input -> capture still openings/rest (`stills/mod.rs:261`) | 64 | Command содержит reservation, frame/focus scope; старый command.blocks/order policy проверить как owner decision, не канал priority |
| save -> capture still saves (`stills/mod.rs:262`) | 20 | Save reservation/confirmation; on drop release и existing loss outcome, не fabricate Saved |
| readback -> capture result (`readback.rs:346`) | 1 per job; jobs max256, shared CPU20/GPU4 | Pixels/permit; result disappearance не равно completed readback; existing cancellation and pool release |
| capture still work -> PNG (`still_png.rs:154,284`) | lanes ×20; reply1 per job | Pixels/job/policy; producer priority queue shared Mutex сейчас; перенос решений owner, transport FIFO; Ticket cancel/promotion/outcome надо подключить, не сделать hidden shared queue |
| PNG -> still work outcome | 1 per Ticket | Saved/Dropped/Failed; disconnected сейчас WorkerClosed; file-before-row/orphan B1; drop исхода не rollback completed OS publication |
| still owner -> still rows (`still_rows.rs:369,251`) | slots1024; half results = halves | Reservation and completed halves; shared references/before/seen сохраняются, missing half terminal/drop не успех |
| UI/session -> controller (`controller.rs:86–89`) | commands8, wake1, complete1, ready1; command reply1 | Start/Pause/Stop и result; latest user разрешил loss любого события, нельзя восстановить reliable Stop отдельным ACK; существующее state/deadline завершение отдельно |
| environment -> worker / worker wake | ready1, worker wake16 | readiness/status/events; shared facts/first fault now WorkerSession; migrate mutable ownership locally, join результат сохранить |
| disk monitor stop (`controller/disk.rs:53`) | 1 | stop notification; timeout/lifecycle != proof доставки |
| clipboard notices/grants/results | 8/8/8 | bounded clipboard data/grant; existing expired/privacy checks и Full accounting |
| context cursor jobs/results | 4/4 | Cursor resources; existing owner IO/terminal errors; не перепутать с PNG provenance |
| context identity requests/results | 64 / 64 | process identity cache jobs, existing bounded cache; stale result fences сохраняются |
| context UIA requests/results | 8/8 | request deadlines/focus/visit/owned COM executor; eviction release не переносит COM affinity |
| context IME requests/results | 2/2 | request/result with scope; existing timeout/privacy fail-closed |
| elevated peer commands/queries/status/input/observations | 8/8/32/256/1024 | IPC serialization and source visit fences; current helper control/query lifecycle не менять механически без callsite review |
| elevated ingress/context queue | 256/1024 | bounded source payloads; native loss/resync and source epochs сохраняются |
| native init/WGC intake ready/probe (`wgc/intake.rs`) | reply1 | actual native operation result; Drop receiver != native stop, preserve shutdown/return ownership |
| failures/health -> controller/journals | current worker/pipeline bounded/coalesced structures | сохранить первый technical cause; coalesced wake не журнал событий, queue drop counter не отдельный unbounded report |
| late approval -> repair / verified media -> repair | сейчас Recorder Mutex + private files / register_video call | заменить agreed owner event routes; capacity=10; existing bounded active jobs у владельца сохранить; B1/B2 разрешены: existing TEMP evidence до завершения приложения |

Таблица не объявляет native callback library/IPC protocol или resource-return permits
новыми lossy channels. Сначала terminal callsite/ownership analysis. В частности
`wgc/returns` reserve-before-acquisition обеспечивает освобождение ресурсов; замена его
гарантированного resource slot на потерю close-команды сломает архитектуру native lifetime.
Оставить внутреннюю синхронизацию ресурсного пула до явного отдельного решения пользователя.

### Транспорт B3 — direct dependency разрешена пользователем

std::sync::mpsc не предоставляет drop-oldest. Cargo.lock уже содержит concurrent-queue 2.5.0
транзитивно; прямого Cargo.toml declaration нет. Разрешённый выбор:
использовать `ConcurrentQueue::bounded` + `force_push` и существующий `pipeline::Wake`.
Официальный API exact 2.5.0:
https://docs.rs/concurrent-queue/2.5.0/concurrent_queue/struct.ConcurrentQueue.html#method.force_push
Возвращаемый displaced value поглощает endpoint, не caller. Direct dependency разрешена, но в этой docs-only доработке Cargo не меняется.
Не обещается formal wait-free: отсутствие ожидания свободного места не исключает atomic retries.

ConcurrentQueue — не готовый endpoint lifecycle: нужны существующие owner close/drop,
receiver ownership, Wake, closed-result mapping и payload release. API close запрещает новые
push, оставляя drain; отсутствие Sender/Receiver refcount нельзя скрывать. Переиспользовать
локальные existing endpoint/worker lifecycle, без framework/дополнительного потока.
B3 закрыт решением пользователя. Локальный endpoint implementation относится к P2.

## 8. P1/P2 handoff и остаток

P1 допускает статическую правку существующего joint fixture: prepare_capture перед frame
work, реальные release, metrics после finish; предыдущие 35/36 стадий не доказывают
production frame loss. Размеры нагрузок и schedule сохранить. Запуск запрещён.

P2 может готовить только разрешённые локальные операции; не подключать drop-oldest к
callsite, ожидающему возврат/retry/reliable ack. Prefix положительно проверяется существующими
row identities текущего job после Buffered flush, см. §5. Полная runtime проверка не выполнена.

Прежний вопрос P0 о суммарном бюджете закрыт прямым решением: каналы по 10 пакетов,
старые пределы обработчиков, без дополнительной синхронизации (§10). B1/B2/B3 разрешены.
PNG pending сохраняется по конкретному ресурсному обоснованию architecture §2.1: checked
4×W×H raw size, CPU20/GPU4/+1 shared budget; whole compressed PNG Vec потребует дополнительной
variable image allocation и budgeting/error plumbing. Универсального max extent нет,
размер определяется фактически принятым native extent. Один active output temp на PNG worker.

### Уточнение области index

`segment::write` индексирует все physical samples закрытого initial segment. Только они
имеют old segment/frame_in_segment media mapping; `slots::Row::withdraw` (280) удаляет
эти поля. `repair::stage_frames` (262) также корректирует nonencoded rows с frame_id:
это отзыв capture provenance, не mapping данного media segment, и для него требуется
отдельный existing predicate по B2. Поэтому index доказательство нельзя расширять на
«все затронутые данные» или на still rows/последующие fragmented mappings. Scope initial
segment mapping ограничен явно; прочие correction inputs надо читать из required journals.

## 9. Последующие решения пользователя и конкретные границы передачи

Этот раздел заменяет прежнюю проблему «ждать каждую отдельно переданную mapping row».
Данные и ВСЕ связанные с ТЕКУЩЕЙ операцией rows/provenance передаются одним payload на
КАЖДОМ hop. Вытеснение unpublished bundle не создаёт ожидания mapping rows. Потеря ссылки
на уже опубликованный shared PNG не удаляет сам PNG. Future uses — отдельные reference+row
operations, не бесконечно расширяемый исходный job; это сохраняет shared FrameWork.

Для видео reuse Publication.staged и published_through: resolve_all сначала обновляет весь
existing index без прежнего publish_resolved на каждой row; затем передаётся готовый
contiguous prefix, включая interleaved nonencoded outcomes. Ранее unresolved slot не
обгоняется encoded-only batch. Старый Verifying entry удерживает существующие summary/
media/index до этого перехода. Merge исполняется локально внутри existing frames journal
owner; он сохраняет global RowKey order нескольких monitors и сам выполняет canonical
install/bookkeeping -> related row writes. Второй lossy ingress после dequeue удаляется.
Это утверждённый локальный перенос, не новый поток/порядок merge/transaction framework.

Существующий per-segment index покрывает physical mappings, но НЕ весь logical prefix.
Размер одного payload ограничен существующим staged_slots; capacity=10 означает десять
таких payload в канале, а не десять строк. Старые segment_pictures, staged_slots и максимум
два Verifying сохраняются. Payload перемещается, не клонируется. Старый lane_rows не
становится числом пакетов у обработчика. Требование прежнего общего row/byte budget
снято явным последующим решением пользователя; credits/продление charges не нужны.

PNG route: pixels+metadata -> PNG current outcome/provenance -> current reference+row half
-> existing bounded before/seen join -> complete row with both file references -> journal.
Ни на одном hop связанные части текущей операции не отправляются независимо. FrameWork
допускает новые attached slots при Encoding; они получают собственные reference operations,
а не требуют переносить unknown future rows в ранний pixels payload. Published intent/
elevated/failed-removal факты остаются в existing TEMP image_provenance. Никакого replay
вытесненной ссылки или автоматического удаления shared file.

После dequeue уже опубликованная текущая операция остаётся у своего owner до existing
local completion/error; channel grouping не делает media+journal атомарными на диске.
При partial I/O failure — прежняя technical cause/Incomplete/full validation, а не ACK.
Correction installation прежний: verified canonical media -> current journal incl tail
-> obsolete cleanup. Expected rows отдельного потерянного unpublished сообщения больше
не служат причиной вечного pending. У received/published операции остались реальные
OS/validation errors и existing Stop/finalization, без новой гарантии доставки.

P1 source/test/measurement changes сохранены; запусков нет. Эта редакция затрагивает
только architecture, plan, P0 boundaries и единое state. Упаковка — после owner review.

## 10. Утверждённые границы: 10 пакетов на канал, старые обработчики

Прямое решение пользователя: «лимит по 10 пакетов на канал, число пакетов у обработчиков
старое, без дополнительных механизмов синхронизации». Оно заменяет прежнее предложение
capacity1 и авторское требование точного равенства суммарного расхода RAM. REL-2 требует
ограниченности; равенство прежним frames 8192 rows/4 MiB не является новым условием выхода.

| Место удержания | Целевой предел и переиспользование |
| --- | --- |
| Каждый мигрируемый канал | Ровно 10 packets, FIFO/drop-oldest; весь current-operation payload с его rows/metadata вытесняется вместе |
| Active video segment | Прежний segment_pictures=B; existing media/index ownership |
| Publication.verifying | Прежние максимум 2 jobs/index; channel=10 не увеличивает этот owner limit |
| Publication.staged | Прежний staged_slots=S=2×(B+4); resolved prefix перемещается, не копируется |
| Frames Merge на монитор | Прежняя одна текущая позиция head адаптируется к iterator одного принятого payload; RowKey сравнивает только следующую Row. Отдельной очереди принятых payload нет |
| PNG/readback/still owners | Прежние active jobs, Reservation/Slot, IMG rules и CPU20/GPU4 shared pool; десятка канала не увеличивает локальные лимиты |
| Correction и journal owners | Прежняя текущая операция и single writer; данные+mapping остаются вместе, второй lossy per-row ingress frames удаляется |

У старого Merge head был одной Row. Новый current payload может содержать до S Row:
число текущих операций не увеличено, но единица удержания стала пакетом. Это необходимая
адаптация согласованной совместной передачи, а не утверждение равенства памяти или
разрешение на новую очередь. При занятом iterator нельзя дренировать канал в VecDeque
пакетов. Другие lanes/control продолжают обслуживаться старым внешним merge-loop.

Для этого участка достаточно конечной оценки: текущий segment и два Verifying дают
не более 3B index Row, staged — S, channel — 10S, current payload — S. Итого не более
3B+12S typed Row на монитор для перечисленных мест. Это консервативная оценка элементов,
не измеренный пик RAM: Vec capacity, shared Arc coverage, кодек и media имеют собственные
старые пределы. Общая сериализованная journalqueue удаляется, её 4 MiB не вычитаются по
каждому монитору. При force_push displaced payload освобождается штатным Drop внутри
send; новый prefix уже изъят из staged, дополнительного накопителя displaced нет.
Для фиксированных fps и числа мониторов объём этого участка не растёт со временем записи.

### 10.1 Abandon без новой очереди и синхронизации

Старый abandon снимает ожидающие lane rows в VecDeque и затем выпускает их в порядке,
а последующие rows отбрасывает. Его while try_recv при конкурентном producer не задаёт
конечного числа итераций; не переносить этот цикл как бесконечный drain пакетов.

Зафиксировать существующую границу progress mark/slot как cutoff допустимых rows и
выполнить конечный drain не более 10 операций приёма. Mark не является атомарным snapshot
состава канала: не обещается точное выделение всех пакетов, ожидавших в один момент.
Сохранить текущий iterator и выпускать допустимые оставшиеся rows через прежний RowKey
merge; следующий принятый пакет занимает тот же current iterator, а не новый накопитель.
Новые rows за cutoff обрабатываются прежней abandoned discard веткой. Конкурентный
producer может вытеснить пакет только по принятой Full/drop-oldest политике; ни cutoff,
ни приём пакета не означают запись/flush. Сохраняются survivor order и first technical
cause. Граница UndeliveredFrames определяется по фактически выпущенным/утраченным данным
прежним способом; нельзя повышать её до mark для неподтверждённых rows или считать
вытеснение доставкой. Локальное состояние — cutoff и счётчик конечного drain в уже
существующей lane. Нет ACK, producer pause, credits, нового потока, lock или очереди.

После drain освобождается current payload; дальнейшие входы abandoned lane отбрасываются
штатным путём. Нельзя бесконечно продлевать snapshot новыми прибывающими сообщениями или
объявлять queued/evicted rows записанными. Конкретный P2/P4 diff проверяет эти пути вместе
с обычным merge и Stop; формальное доказательство побайтового равенства RAM не требуется.

P0 документы статически приняты овнерами пункта и плана после scoped review. P1 сохранён; production/PDF не менялись.
Сборки, тесты, форматирование и приложение не запускались. После принятия P0 следующий
шаг — P2 с указанными пределами, без повторного согласования capacity и B1/B2/B3.


## 11. P3: current-operation correction inputs

The user explicitly permits the existing source/resolved/start/end sort files for ONE
late-event correction, removed afterward. This closes the former file-free source-order
blocker; the rejected cubic replay is not present. `with_correction_source` reads exactly
the writer's complete raw prefix, validates original revision and normalizes directly into
the old 1024-record sort chunks/fan-in 16. `with_resolved` reuses the old reconciliation and
start/end sorts for one admission. Each scope creates its own directory and removes it
on success/error after readers close. Cleanup failure after successful work is an error;
an operation failure remains the first cause. These disposable writes flush buffers,
not physical disk. No allowed .idx, mapping.bin, image_states or snapshot database returns.

`PermissionBatch` sorts the bounded job seeds and sweeps old `allowed_runs` once, retaining
only complete runs containing at least one seed. At most one run per seed is retained,
regardless of how many unrelated runs the history contains. Capture bounds are inclusive;
display is half-open. Lookup requires matching admission/source and domain containment.
Full containing runs also validate joined/post-encode actual bounds; no exact-seed lookup
or per-picture history pass. `stage_current_segment` supplies capture and guarded display
seeds, reads the actual container bounds once and reuses the common `repair_segment`.
Unchanged media remains in place. Mapping is bounded by the existing segment picture limit.

`image_decisions` handles one digest and one already resolved admission. It streams the
fixed still/provenance prefixes plus unchanged bounded unfinished uses, using chunks of
1024 capture requests and the same PermissionBatch. It shares still validation, withdrawal
and provenance decisions with the old row transformation. Successful elevated publication
protects the digest; failed elevated intent does not. Per-admission results contain only
the old two flags, expected/covered capture-use counts and the last admission. `include`
requires increasing admissions and the same expected count; `revoked` rejects incomplete
coverage. Thus an absent/mismatched admission cannot turn into a deletion decision.
A None-domain scan initializes known facts/coverage, also when the domain list is empty.

P4 call order: hold the received correction's existing stable prefix/current-operation
view and retain the existing terminal evidence-failure/cancellation checks in the
source operation's check callback. The local SourceOrder has no Recorder.failed link;
a flushed prefix alone does not certify ingress health. Enter source scope; stream the existing lifecycle domains (plus the current live
domain through its existing owner); enter one resolved scope per ordinary admission;
process bounded segment/PNG batches; fully validate domain/use coverage; install verified
canonical media, rewrite CURRENT journal through its owner, then old cleanup. Source sort
is not repeated per picture or PNG chunk, and resolved sorts are not inside chunk loops.
Do not publish partial callback results before all validation succeeds. No snapshot file,
manager or new synchronization is required by these local prerequisites.

Cost: source/derived sorting is O(N log N) disk work using O(1024) records and fan-in16.
Each bounded permission batch streams the three resolved cursors in O(N), plus O(K log K)
seed sorting/O(K) matching, retaining O(K) runs. A PNG domain pass scans its existing uses
and runs one timeline pass per 1024 matching capture requests; it never re-sorts per chunk.
This is not a measured runtime improvement. The full history is never held in RAM.

Old connected staging remains until P4. The prepared physical mapping does not replace
nonencoded-frame authorization, frame summary reconciliation or service-row filtering.
P4 must use the existing lifecycle visitor/owner rules, including final full checking;
P5 removes the obsolete storage producers AND consumers. Original PDF unchanged.
No build, test, formatter, application or benchmark has run. P3 is statically accepted by point and plan owners; P4 is next.
