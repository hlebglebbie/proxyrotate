# proxyrotator

**Русский** · [English](#english)

![Живой сеанс proxyrotator: 20 000 прокси в пуле, ротация через здоровые апстримы](assets/demo.png)

Локальный HTTP/HTTPS-прокси, который сам скачивает публичные списки прокси с GitHub,
постоянно проверяет их и отдаёт вашему клиенту только живые апстримы — с ротацией и
прозрачным повтором запроса на следующем прокси.

---

<a id="russian"></a>

## Русский

### Что это

`proxyrotator` поднимает на `127.0.0.1:5059` обычный HTTP-прокси (включая `CONNECT`,
то есть HTTPS). Запросы раскидываются по кругу между живыми прокси из пула, который
непрерывно пополняется из 13 публичных списков и непрерывно же проверяется. Мёртвый
апстрим вылетает из ротации за секунды, а клиент этого не замечает: запрос повторяется
на следующем прокси.

Всё это видно в терминальном интерфейсе: таблица прокси, задержки, счётчики успехов и
ошибок, лента событий и статистика трафика.

### Возможности

- **Ротация живых апстримов** — round-robin по проверенным прокси, до 4 попыток на запрос.
- **Повтор без потерь** — если прокси умер во время запроса, уже отправленные клиентом
  байты буферизуются и переигрываются на следующем апстриме (`--retries`).
- **Трёхуровневая проверка** — полный `CONNECT` + TLS-рукопожатие с проверкой сертификата
  + запрос; только рукопожатие `CONNECT`; обычный запрос в absolute-form. Прокси, который
  умеет только `http://`, помечается отдельно и не получает HTTPS-трафик.
- **Две петли здоровья** — быстрый обход живых прокси каждые 10 с и инвентаризация
  непроверенных/давно мёртвых, чтобы пул рос.
- **Атомарные снимки пула** — горячий путь обслуживания не берёт блокировок
  (`arc-swap` + атомики на каждой записи).
- **TUI на ratatui** — таблица со статусом, задержкой, счётчиками, источником; фильтр
  «только живые»; пауза проверок; ручное обновление списков; повторная проверка всего пула.
- **Headless-режим** — `--headless` для запуска в фоне, логи в stdout.
- **Локальные списки** — `--proxy-file` для своих прокси (`ip:port` на строку), loopback разрешён.
- **Без внешних сервисов и ключей** — только публичные списки в открытом доступе.

### Сборка и запуск

Нужен Rust с поддержкой edition 2024 (1.85+).

```bash
cargo build --release
./target/release/proxyrotator
```

Или сразу в фоне, без TUI:

```bash
./target/release/proxyrotator --headless --port 5060
```

Пулу нужно время на «прогрев»: первые живые прокси появляются в течение полуминуты,
полный пул — примерно за минуту, в зависимости от скорости списков.

### Использование

```bash
# обычный HTTP
curl -x http://127.0.0.1:5059 http://example.com

# HTTPS через CONNECT
curl -x http://127.0.0.1:5059 https://example.com
```

То же самое через переменные окружения:

```bash
export http_proxy=http://127.0.0.1:5059
export https_proxy=http://127.0.0.1:5059
```

Пока пул не прогрелся, прокси отвечает `503` с текстовым пояснением — это нормально.

### Ключи командной строки

| Ключ | Значение | По умолчанию |
| --- | --- | --- |
| `-l, --listen <ADDR>` | адрес прослушивания | `127.0.0.1:5059` |
| `-p, --port <PORT>` | порт (сокращение для `--listen`) | `5059` |
| `--refresh <SECS>` | как часто перекачивать списки | `120` |
| `--check-interval <SECS>` | как часто перепроверять живые прокси | `10` |
| `--dead-retry <SECS>` | через сколько снова проверять мёртвые | `300` |
| `--timeout <MS>` | бюджет одной проверки | `4500` |
| `--connect-timeout <MS>` | таймаут подключения к апстриму | `2500` |
| `--concurrency <N>` | параллельных проверок | `400` |
| `--retries <N>` | апстримов на один запрос | `4` |
| `--request-timeout <SECS>` | предел времени на запрос клиента | `20` |
| `--max-proxies <N>` | размер пула | `20000` |
| `--proxy-file <PATH>` | свои прокси из файла (можно несколько раз) | — |
| `--no-fetch` | не скачивать списки | выкл. |
| `--headless`, `--no-tui` | без TUI, логи в stdout | выкл. |
| `-h, --help` | справка | — |

### Клавиши в TUI

| Клавиша | Действие |
| --- | --- |
| `q`, `Esc`, `Ctrl-C` | выход |
| `r` | перекачать списки сейчас |
| `t` | перепроверить весь пул |
| `space` | пауза/продолжить проверки |
| `f` | фильтр «только живые» |
| `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `Home`/`End` | прокрутка |

### Как это работает

1. **Скачивание.** 13 публичных списков качаются параллельно; каждый распарсенный список
   сразу попадает в пул, не дожидаясь остальных. Поддерживаются форматы `ip:port`,
   `ip:port:user:pass`, `user:pass@ip:port`, `[v6]:port`, префиксы `http(s)://`;
   SOCKS и приватные адреса отбрасываются.
2. **Проверка.** Прокси проходят трёхуровневый тест (см. выше), результат — задержка и
   признак поддержки `CONNECT`. Проверка не ограничивается кодом ответа: один из таргетов
   требует конкретного маркера в теле, поэтому прокси, подсовывающий свою заглушку вместо
   реального ответа, не проходит.
3. **Поддержание пула.** Каждые 10 с живые перепроверяются, мёртвые — раз в 5 минут,
   новые — по инвентаризационному обходу. Два провала реального трафика подряд выбрасывают
   прокси из ротации.
4. **Обслуживание.** На каждое соединение выбирается следующий живой апстрим (для HTTPS —
   только умеющий `CONNECT`). Если он не отвечает, запрос целиком переигрывается на
   следующем: клиент получает ответ, а не ошибку.

### Ограничения и предостережения

- Публичные прокси — **чужие машины**. Они видят ваш трафик (для HTTPS — только
  метаданные, но всё равно). Не пропускайте через них пароли, токены и приватные данные.
- Доступность списков и самих прокси непредсказуема: часть адресов мертва ещё до попадания
  в пул, часть умирает через минуту. Это нормальный режим работы такого пула.
- Поддерживается только HTTP (`http://` и `CONNECT`). SOCKS нет.
- По умолчанию прокси слушает только loopback. Не выставляйте его наружу без
  аутентификации — это открытый релей.
- Инструмент для тестов, парсинга и учебных задач. Уважайте условия использования
  сайтов, которые посещаете, и не создавайте нагрузку, которую они не разрешают.

### Тесты

```bash
cargo test
```

### Лицензия

MIT — см. [LICENSE](LICENSE).

---

<a id="english"></a>

## English

**English** · [Русский](#russian)

### What it is

`proxyrotator` runs a regular HTTP proxy (including `CONNECT`, so HTTPS works) on
`127.0.0.1:5059`. Requests are rotated round-robin over a pool of live upstreams that is
continuously refilled from 13 public proxy lists and continuously re-verified. A dead
upstream leaves the rotation within seconds and the client never notices: the request is
replayed on the next proxy.

All of it is visible in the terminal UI: a proxy table with latency, OK/error counters, an
events log and traffic stats.

### Features

- **Rotation over live upstreams** — round-robin across verified proxies, up to 4 attempts
  per request.
- **Lossless retry** — if an upstream dies mid-request, the bytes the client already sent are
  buffered and replayed on the next proxy (`--retries`).
- **Three-tier verification** — full `CONNECT` + TLS handshake with certificate validation +
  request; `CONNECT` handshake only; plain absolute-form request. Proxies that only speak
  `http://` are marked as such and never receive HTTPS traffic.
- **Two health loops** — a fast sweep over alive proxies every 10 s plus an inventory sweep
  over untested and long-dead ones, so the pool keeps growing.
- **Lock-free pool snapshots** — the serving path never takes a lock (`arc-swap` plus
  per-entry atomics).
- **ratatui TUI** — status, latency, counters and source per proxy; alive-only filter; pause
  probing; manual list refresh; re-probe the whole pool.
- **Headless mode** — `--headless` for running in the background with stdout logs.
- **Local lists** — `--proxy-file` for your own proxies (`ip:port` per line), loopback allowed.
- **No external services or API keys** — only public, openly available lists.

### Build and run

Requires Rust with edition 2024 support (1.85+).

```bash
cargo build --release
./target/release/proxyrotator
```

Or headless, in the background:

```bash
./target/release/proxyrotator --headless --port 5060
```

The pool needs a warm-up: the first live proxies appear within half a minute, the full pool
in about a minute, depending on how fast the lists download.

### Usage

```bash
# plain HTTP
curl -x http://127.0.0.1:5059 http://example.com

# HTTPS through CONNECT
curl -x http://127.0.0.1:5059 https://example.com
```

Or through environment variables:

```bash
export http_proxy=http://127.0.0.1:5059
export https_proxy=http://127.0.0.1:5059
```

Until the pool is warm the proxy answers `503` with a plain-text explanation; that is
expected.

### Command line

| Flag | Meaning | Default |
| --- | --- | --- |
| `-l, --listen <ADDR>` | listen address | `127.0.0.1:5059` |
| `-p, --port <PORT>` | port (shorthand for `--listen`) | `5059` |
| `--refresh <SECS>` | re-download the lists every N seconds | `120` |
| `--check-interval <SECS>` | re-verify alive proxies every N seconds | `10` |
| `--dead-retry <SECS>` | re-probe dead proxies after N seconds | `300` |
| `--timeout <MS>` | per-probe budget | `4500` |
| `--connect-timeout <MS>` | upstream connect timeout | `2500` |
| `--concurrency <N>` | parallel probes | `400` |
| `--retries <N>` | upstreams tried per request | `4` |
| `--request-timeout <SECS>` | cap per client request | `20` |
| `--max-proxies <N>` | pool size cap | `20000` |
| `--proxy-file <PATH>` | extra proxies from a file (repeatable) | — |
| `--no-fetch` | do not download the lists | off |
| `--headless`, `--no-tui` | no TUI, log to stdout | off |
| `-h, --help` | show help | — |

### TUI keys

| Key | Action |
| --- | --- |
| `q`, `Esc`, `Ctrl-C` | quit |
| `r` | refresh the lists now |
| `t` | re-probe everything |
| `space` | pause/resume probing |
| `f` | alive-only filter |
| `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `Home`/`End` | scroll |

### How it works

1. **Download.** All 13 public lists are fetched in parallel; each parsed list is merged into
   the pool as soon as it arrives, without waiting for the others. Accepted forms:
   `ip:port`, `ip:port:user:pass`, `user:pass@ip:port`, `[v6]:port`, optional `http(s)://`
   prefix. SOCKS and private addresses are dropped.
2. **Verification.** Each proxy goes through the three-tier probe described above; the result
   is a latency plus a `CONNECT` capability flag. Verification goes beyond the status code:
   one of the targets requires a specific body marker, so a proxy that substitutes its own
   canned page instead of a real response does not pass.
3. **Pool upkeep.** Alive proxies are re-checked every 10 s, dead ones every 5 minutes, new
   ones through the inventory sweep. Two consecutive real-traffic failures evict a proxy.
4. **Serving.** Each connection gets the next live upstream (for HTTPS, only `CONNECT`-capable
   ones). If it fails, the whole request is replayed on the next proxy, so the client gets a
   response instead of an error.

### Limitations and warnings

- Public proxies are **someone else's machines**. They see your traffic (for HTTPS only the
  metadata, but still). Never route passwords, tokens or private data through them.
- Availability of both the lists and the proxies is unpredictable: some addresses are dead
  before they even enter the pool, others die a minute later. That is normal for this kind
  of pool.
- Only HTTP is supported (`http://` and `CONNECT`). No SOCKS.
- By default the proxy listens on loopback only. Do not expose it without authentication —
  it is an open relay.
- A tool for testing, scraping experiments and learning. Respect the terms of service and
  rate limits of the sites you visit.

### Tests

```bash
cargo test
```

### License

MIT — see [LICENSE](LICENSE).
