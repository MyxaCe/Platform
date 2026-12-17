use async_trait::async_trait;
use bigdecimal::BigDecimal;
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::{Pool, Postgres, Row};

use broker::journal::{AccountEvent, Operator, Origin};
use broker::{AccountSnapshot, ClosedDeal, PendingOrder, PosSide, Position, QuoteRate};
use domain::account::{AccountKind, UserId};

use crate::money::{from_numeric, to_numeric};
use crate::{
    InstrumentRow, LoadedState, NewInstrument, OutboxClaim, OutboxRecord, Persistence, StoreError,
};

fn instrument_from_row(r: &PgRow) -> Result<InstrumentRow, StoreError> {
    let id: i32 = r.get("id");
    let pd: i16 = r.get("price_decimals");
    let qd: i16 = r.get("qty_decimals");
    let bad = || StoreError(format!("инструмент {id}: строка реестра не читается"));
    Ok(InstrumentRow {
        id: u32::try_from(id).map_err(|_| bad())?,
        symbol: r.get("symbol"),
        source: r.get("source"),
        provider_symbol: r.get("provider_symbol"),
        price_decimals: u8::try_from(pd).map_err(|_| bad())?,
        qty_decimals: u8::try_from(qd).map_err(|_| bad())?,
    })
}

fn db(e: sqlx::Error) -> StoreError {
    StoreError(e.to_string())
}

const SIDE_LONG: i16 = 0;
const SIDE_SHORT: i16 = 1;

fn side_to_db(s: PosSide) -> i16 {
    match s {
        PosSide::Long => SIDE_LONG,
        PosSide::Short => SIDE_SHORT,
    }
}
fn model_to_db(m: broker::PositionModel) -> i16 {
    match m {
        broker::PositionModel::Hedging => 0,
        broker::PositionModel::Netting => 1,
    }
}
fn model_from_db(v: i16) -> broker::PositionModel {
    match v {
        1 => broker::PositionModel::Netting,
        0 => broker::PositionModel::Hedging,
        other => {
            eprintln!("[persistence] неизвестная модель позиций в БД: {other}, читаем как hedging");
            broker::PositionModel::Hedging
        }
    }
}

fn side_from_db(v: i16) -> PosSide {
    if v == SIDE_SHORT {
        PosSide::Short
    } else {
        PosSide::Long
    }
}

pub struct PgStore {
    pool: Pool<Postgres>,
}

impl PgStore {
    pub async fn connect(url: &str) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(std::time::Duration::from_secs(10))
            .connect(url)
            .await
            .map_err(db)?;
        Ok(Self { pool })
    }
}

const SCHEMA: &str = r#"
-- Внешняя личность SSO (tenant, sub) → внутренний user_id (ADR-023, Т2).
-- Последовательность стартует с 1000, чтобы не пересечься с легаси-счетами.
CREATE SEQUENCE IF NOT EXISTS identity_seq START 1000;
CREATE TABLE IF NOT EXISTS identities (
  user_id     BIGINT PRIMARY KEY DEFAULT nextval('identity_seq'),
  tenant      TEXT NOT NULL,
  sub         TEXT NOT NULL,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (tenant, sub)
);
-- Демо и реальный счёт одного человека (demo-money): ключ (tenant, sub, kind).
-- Все существующие строки — демо: другого рода до этой колонки не было.
ALTER TABLE identities ADD COLUMN IF NOT EXISTS account_kind TEXT NOT NULL DEFAULT 'demo';
ALTER TABLE identities DROP CONSTRAINT IF EXISTS identities_tenant_sub_key;
CREATE UNIQUE INDEX IF NOT EXISTS identities_tenant_sub_kind ON identities (tenant, sub, account_kind);
CREATE TABLE IF NOT EXISTS accounts (
  user_id     BIGINT PRIMARY KEY,
  balance     NUMERIC(38,0) NOT NULL,
  next_id     BIGINT NOT NULL
);
-- Модель ведения позиций счёта (ADR-025): 0 — хеджирование, 1 — неттинг.
-- Отдельным ALTER, а не полем в CREATE: у существующих баз таблица уже есть, и
-- CREATE TABLE IF NOT EXISTS её не тронет. DEFAULT 0 — не догадка: до 2026-09-04
-- другой модели в коде не существовало, значит все прежние счета хеджирующие.
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS model SMALLINT NOT NULL DEFAULT 0;
-- Профиль счёта (TRM-44): владелец, род, происхождение, категория при открытии,
-- валюта. Отдельными ALTER по той же причине, что `model`: у существующих баз
-- таблица уже есть, и CREATE TABLE IF NOT EXISTS её не тронет.
--
-- УМОЛЧАНИЯ ОПИСЫВАЮТ ИСТОРИЮ, А НЕ УДОБСТВО. До 2026-10-24 в терминале
-- существовали только демо-счета в долларах, заведённые регистрацией, и все
-- клиенты считались розничными: другого рода счетов не было. Поэтому
-- `DEFAULT` здесь — утверждение о прошлом, которое можно проверить, а не
-- значение, подставленное чтобы столбец не был пустым.
--
-- `owner` отдельным столбцом при том, что сегодня он равен `user_id`: ключ
-- завтра станет идентификатором СЧЁТА, а владелец останется владельцем.
-- Заполняется из `user_id` ровно затем, чтобы миграции потом не потребовалось.
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS owner_user_id BIGINT;
UPDATE accounts SET owner_user_id = user_id WHERE owner_user_id IS NULL;
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'demo';
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS origin TEXT NOT NULL DEFAULT 'registration';
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS category_at_open TEXT NOT NULL DEFAULT 'retail';
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS currency TEXT NOT NULL DEFAULT 'USD';
-- Точность валюты лежит РЯДОМ с кодом (TRM-55). Не выводится из справочника при
-- каждом чтении: суммы хранятся целыми в наименьшей единице, и смысл
-- записанного числа задаёт именно это значение. Правка справочника иначе молча
-- переписала бы смысл всех прошлых сумм счёта.
--
-- Расхождение с перечнем кода ловится при чтении и даёт ОТКАЗ: «доллар с тремя
-- знаками» — это испорченная строка, а не валюта.
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS currency_minor_units SMALLINT NOT NULL DEFAULT 2;
-- Плечо СЧЁТА для новых позиций (Р-446). NULL — не назначали, действует плечо
-- площадки (`PLATFORM_LEVERAGE`). NULL, а не DEFAULT 1: «не назначали» и
-- «назначили 1:1» — разные вещи, и счёт, заведённый до столбца, обязан
-- торговать так же, как торговал. Источник истины — запись `leverage_set`
-- журнала; столбец — слепок, сверяемый с ней на старте.
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS leverage BIGINT;
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS leverage_classes TEXT;
-- Тариф СЧЁТА для новых позиций (решение владельца 10.11): наценка на спред и
-- комиссия за сделку, в базисных пунктах. DEFAULT 0 — «без тарифа», и это
-- факт истории: до столбцов наценки и комиссии не было. Источник истины —
-- запись `fees_set` журнала; столбцы — слепок, сверяемый с ней на старте.
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS markup_bps BIGINT NOT NULL DEFAULT 0;
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS commission_bps BIGINT NOT NULL DEFAULT 0;

-- НЕИЗМЕНЯЕМОСТЬ ПРОФИЛЯ — МЕХАНИЗМОМ, А НЕ ДИСЦИПЛИНОЙ (TRM-55, требование
-- владельца). Отсутствие профиля в `DO UPDATE` защищает только от нашего же
-- кода; прямой `UPDATE` по таблице его обходит. Запрет обязан стоять там, где
-- данные, — как у журнала, который закрыт от правок тем же способом.
--
-- Смена валюты у живого счёта означает, что прошлые суммы посчитаны в одной
-- наименьшей единице, а читаются в другой: деньги меняются в 10^n раз, и ни
-- одна проверка этого не заметит, потому что число осталось прежним.
CREATE OR REPLACE FUNCTION accounts_profile_is_immutable() RETURNS trigger AS $fn$
BEGIN
  IF NEW.currency IS DISTINCT FROM OLD.currency
     OR NEW.currency_minor_units IS DISTINCT FROM OLD.currency_minor_units
     OR NEW.kind IS DISTINCT FROM OLD.kind
     OR NEW.origin IS DISTINCT FROM OLD.origin
     OR NEW.category_at_open IS DISTINCT FROM OLD.category_at_open
     -- Заполнение ПУСТОГО владельца — не смена, а достройка строки, которой
     -- столбца раньше не существовало. Запрет на неё превратил бы саму
     -- миграцию в нарушение: `UPDATE … WHERE owner_user_id IS NULL` выше —
     -- это и есть достройка.
     OR (OLD.owner_user_id IS NOT NULL
         AND NEW.owner_user_id IS DISTINCT FROM OLD.owner_user_id) THEN
    RAISE EXCEPTION 'account profile is immutable: account % is a different account, not an edit', NEW.user_id;
  END IF;
  RETURN NEW;
END;
$fn$ LANGUAGE plpgsql;
DROP TRIGGER IF EXISTS accounts_profile_no_update ON accounts;
CREATE TRIGGER accounts_profile_no_update
  BEFORE UPDATE ON accounts
  FOR EACH ROW EXECUTE FUNCTION accounts_profile_is_immutable();
CREATE TABLE IF NOT EXISTS positions (
  user_id     BIGINT NOT NULL,
  id          BIGINT NOT NULL,
  instrument  INTEGER NOT NULL,
  side        SMALLINT NOT NULL,
  qty         BIGINT NOT NULL,
  entry       BIGINT NOT NULL,
  pd          SMALLINT NOT NULL,
  qd          SMALLINT NOT NULL,
  margin      NUMERIC(38,0) NOT NULL,
  sl          BIGINT,
  tp          BIGINT,
  PRIMARY KEY (user_id, id)
);
-- Плечо позиции (TRM-53). Снимок на момент открытия: маржа под позицией
-- посчитана по действовавшему плечу, и пересчёт задним числом либо освободил
-- бы маржу, которую человек не освобождал, либо потребовал бы сверх той, на
-- которую он соглашался.
--
-- DEFAULT 1 — факт истории: до TRM-53 другого плеча в терминале не было.
--
-- **Стоит СРАЗУ ПОСЛЕ создания таблицы, и это не стиль.** `ALTER` до `CREATE`
-- валит весь DDL — но только на пустой базе: на обжитой таблица уже есть, и
-- ошибка не видна. Сначала и стоял выше; нашлось живым прогоном против чистой
-- базы, поднятой специально для этого. Цена пропуска — новое окружение, в
-- котором шлюз не стартует вообще.
ALTER TABLE positions ADD COLUMN IF NOT EXISTS leverage BIGINT NOT NULL DEFAULT 1;
-- Тариф позиции — снимок на момент открытия (10.11), и накопленный по ней
-- доход площадки, ещё не отнесённый к закрытой сделке. Нули — факт истории:
-- позиции, открытые до тарифов, открыты без наценки и комиссии.
ALTER TABLE positions ADD COLUMN IF NOT EXISTS markup_bps BIGINT NOT NULL DEFAULT 0;
ALTER TABLE positions ADD COLUMN IF NOT EXISTS commission_bps BIGINT NOT NULL DEFAULT 0;
ALTER TABLE positions ADD COLUMN IF NOT EXISTS commission_paid NUMERIC(38,0) NOT NULL DEFAULT 0;
ALTER TABLE positions ADD COLUMN IF NOT EXISTS markup_paid NUMERIC(38,0) NOT NULL DEFAULT 0;
-- Курс пересчёта валюты котировки в валюту счёта на момент открытия позиции
-- (рациональная дробь conv_num / conv_den). 1/1 — факт истории: до пересчёта
-- все позиции считались в валюте счёта 1:1.
ALTER TABLE positions ADD COLUMN IF NOT EXISTS conv_num BIGINT NOT NULL DEFAULT 1;
ALTER TABLE positions ADD COLUMN IF NOT EXISTS conv_den BIGINT NOT NULL DEFAULT 1;
CREATE TABLE IF NOT EXISTS pendings (
  user_id     BIGINT NOT NULL,
  id          BIGINT NOT NULL,
  instrument  INTEGER NOT NULL,
  side        SMALLINT NOT NULL,
  qty         BIGINT NOT NULL,
  price       BIGINT NOT NULL,
  pd          SMALLINT NOT NULL,
  qd          SMALLINT NOT NULL,
  sl          BIGINT,
  tp          BIGINT,
  PRIMARY KEY (user_id, id)
);
CREATE TABLE IF NOT EXISTS closed_deals (
  user_id     BIGINT NOT NULL,
  idx         BIGINT NOT NULL,
  instrument  INTEGER NOT NULL,
  side        SMALLINT NOT NULL,
  qty         BIGINT NOT NULL,
  entry       BIGINT NOT NULL,
  exit        BIGINT NOT NULL,
  pnl         NUMERIC(38,0) NOT NULL,
  pd          SMALLINT NOT NULL,
  qd          SMALLINT NOT NULL,
  closed_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (user_id, idx)
);
CREATE INDEX IF NOT EXISTS closed_deals_user_idx ON closed_deals (user_id, idx DESC);
-- Проскальзывание наружу (TRM-38). `exit` — цена ИСПОЛНЕНИЯ, `level` — уровень,
-- который ставил человек; их разница и есть проскальзывание. Отдельным ALTER,
-- а не полем в CREATE: у существующих баз таблица уже есть.
--
-- ОБА СТОЛБЦА NULLABLE И БЕЗ DEFAULT — это не недосмотр. У сделок, закрытых до
-- этой правки, мы НЕ ЗНАЕМ ни уровня, ни было ли закрытие на разрыве. `DEFAULT
-- false` для `across_gap` утверждал бы, что разрыва не было, — то есть отвечал
-- бы за прошлое, которого не видел. NULL означает «неизвестно», и читатель
-- обязан отличать его от «нет».
ALTER TABLE closed_deals ADD COLUMN IF NOT EXISTS level BIGINT;
ALTER TABLE closed_deals ADD COLUMN IF NOT EXISTS across_gap BOOLEAN;
-- Доход площадки со сделки (10.11): комиссия и наценка, отнесённые к ней, —
-- по ним сайт считает кешбэк и долю IB. Нули у сделок до тарифов — факт: их
-- не было. `market_exit` — рыночная цена закрытия до наценки; NULL — сделка
-- закрыта до появления столбца, и цену мы не знаем.
ALTER TABLE closed_deals ADD COLUMN IF NOT EXISTS commission NUMERIC(38,0) NOT NULL DEFAULT 0;
ALTER TABLE closed_deals ADD COLUMN IF NOT EXISTS markup NUMERIC(38,0) NOT NULL DEFAULT 0;
ALTER TABLE closed_deals ADD COLUMN IF NOT EXISTS market_exit BIGINT;

-- ===================== Журнал событий счёта (TRM-13) ========================
-- Лента пополняется только добавлением. `kind` хранится ровно той канонической
-- строкой, по которой считался отпечаток: «что подписано» и «что лежит в базе» —
-- буквально одно и то же, и round-trip проверяется тестом без живой БД.
-- Отпечатки — 32 hex-символа (128 бит), TEXT: в NUMERIC они не нужны, по ним не
-- считают, их сравнивают.
CREATE TABLE IF NOT EXISTS account_events (
  user_id     BIGINT NOT NULL,
  seq         BIGINT NOT NULL,
  at_ms       BIGINT NOT NULL,
  origin      TEXT NOT NULL,
  who         TEXT,
  reason      TEXT,
  incident    TEXT,
  kind        TEXT NOT NULL,
  prev_hash   TEXT NOT NULL,
  hash        TEXT NOT NULL,
  PRIMARY KEY (user_id, seq)
);
-- Неизменяемость на уровне БД, а не на честном слове приложения: править журнал не
-- может и тот код, который в него пишет (Р-049). Образец — журнал аудита CMS.
CREATE OR REPLACE FUNCTION account_events_append_only() RETURNS trigger AS $fn$
BEGIN
  RAISE EXCEPTION 'account_events is append-only: % denied', TG_OP;
END;
$fn$ LANGUAGE plpgsql;
DROP TRIGGER IF EXISTS account_events_no_update ON account_events;
CREATE TRIGGER account_events_no_update
  BEFORE UPDATE OR DELETE ON account_events
  FOR EACH ROW EXECUTE FUNCTION account_events_append_only();

-- =============== Исходящая очередь шины (TRM-40, transactional outbox) ======
-- Лежит рядом со слепком и журналом и наполняется ТОЙ ЖЕ транзакцией: событие о
-- сделке, потерянное на перезапуске, — это деньги. До этой таблицы исходящей
-- очередью звался массив в памяти процесса (Р-204).
--
-- Схема — зеркало `outbox` релея платформы (их `db/init/001_init.sql`), имена
-- столбцов те же намеренно: два разных имени для одного смысла однажды разойдутся,
-- а эксплуатирует их один человек.
--
-- `payload` — конверт ЦЕЛИКОМ, собранный в момент сделки. Релей его не
-- пересобирает: иначе форма события зависела бы от версии кода в момент отправки,
-- а не в момент сделки, и строка, пролежавшая через выкатку, уехала бы в чужом виде.
-- Настройки площадки (сайта), не счёта: минимальное расстояние стоп-лосса и
-- тейк-профита от цены, в базисных пунктах (10 bps = 0.1 %). Пишет сайт через
-- `PUT /internal/sites/{tenant}/settings/stops`.
--
-- Отдельной таблицей, а НЕ записью журнала счёта, и это условие отката: новый
-- вид записи в журнале прежний образ не разберёт и отправит счёт в карантин, а
-- незнакомую таблицу он просто не читает. Строки нет — действует MIN_STOP_BPS
-- окружения.
CREATE TABLE IF NOT EXISTS site_settings (
  tenant TEXT PRIMARY KEY,
  min_stop_bps BIGINT NOT NULL CHECK (min_stop_bps BETWEEN 0 AND 10000),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS bus_outbox (
  id              BIGSERIAL PRIMARY KEY,
  event_id        TEXT NOT NULL UNIQUE,
  routing_key     TEXT NOT NULL,
  payload         JSONB NOT NULL,
  occurred_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
  published_at    TIMESTAMPTZ,
  attempts        INT NOT NULL DEFAULT 0,
  next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  last_error      TEXT
);
-- Частичный индекс: выборка релея смотрит только на неотправленные, и расти она
-- не должна вместе с историей отправленных.
CREATE INDEX IF NOT EXISTS bus_outbox_unpublished_idx
  ON bus_outbox (next_attempt_at)
  WHERE published_at IS NULL;
CREATE SEQUENCE IF NOT EXISTS instrument_id_seq START 31;
CREATE TABLE IF NOT EXISTS instruments (
  id              INTEGER PRIMARY KEY CHECK (id > 0),
  symbol          TEXT NOT NULL UNIQUE,
  source          TEXT NOT NULL CHECK (source IN ('v1', 'v2')),
  provider_symbol TEXT NOT NULL,
  price_decimals  SMALLINT NOT NULL CHECK (price_decimals BETWEEN 0 AND 12),
  qty_decimals    SMALLINT NOT NULL CHECK (qty_decimals BETWEEN 0 AND 12),
  registered_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE OR REPLACE FUNCTION instruments_are_immutable() RETURNS trigger AS $fn$
BEGIN
  RAISE EXCEPTION 'instruments is immutable: % denied', TG_OP;
END;
$fn$ LANGUAGE plpgsql;
DROP TRIGGER IF EXISTS instruments_no_change ON instruments;
CREATE TRIGGER instruments_no_change
  BEFORE UPDATE OR DELETE ON instruments
  FOR EACH ROW EXECUTE FUNCTION instruments_are_immutable();
"#;

fn hash_to_db(h: u128) -> String {
    format!("{h:032x}")
}
fn hash_from_db(s: &str) -> Result<u128, StoreError> {
    u128::from_str_radix(s, 16)
        .map_err(|_| StoreError(format!("журнал: отпечаток «{s}» не читается")))
}

fn event_from_row(r: &PgRow) -> Result<AccountEvent, StoreError> {
    let seq = r.get::<i64, _>("seq") as u64;
    let bad = |what: &str| StoreError(format!("журнал: запись №{seq} не читается ({what})"));
    let origin = match r.get::<String, _>("origin").as_str() {
        "system" => Origin::System,
        "client" => Origin::Client,
        "operator" => {
            let who = r.get::<Option<String>, _>("who").unwrap_or_default();
            let reason = r.get::<Option<String>, _>("reason").unwrap_or_default();
            let incident = r.get::<Option<String>, _>("incident").unwrap_or_default();
            Origin::Operator(
                Operator::new(&who, &reason, &incident).map_err(|e| bad(&e.to_string()))?,
            )
        }
        other => return Err(bad(&format!("неизвестный источник «{other}»"))),
    };
    let canon = r.get::<String, _>("kind");
    let prev = hash_from_db(&r.get::<String, _>("prev_hash"))?;
    let hash = hash_from_db(&r.get::<String, _>("hash"))?;
    AccountEvent::from_storage(seq, r.get::<i64, _>("at_ms"), origin, &canon, prev, hash)
        .map_err(|e| bad(&e.to_string()))
}

#[async_trait]
impl Persistence for PgStore {
    async fn init(&self) -> Result<(), StoreError> {
        sqlx::raw_sql(SCHEMA)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn load_all(&self) -> Result<LoadedState, StoreError> {
        let acc_rows = sqlx::query(
            "SELECT user_id, balance, next_id, model, leverage, leverage_classes, markup_bps, commission_bps, owner_user_id, kind, origin, category_at_open, currency, currency_minor_units
               FROM accounts ORDER BY user_id",
        )
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;

        let mut accounts = Vec::new();
        for acc in &acc_rows {
            let uid = UserId(acc.get::<i64, _>("user_id") as u64);
            let id_db = uid.0 as i64;
            let balance = from_numeric(&acc.get::<BigDecimal, _>("balance"))?;
            let next_id = acc.get::<i64, _>("next_id") as u64;

            let model = model_from_db(acc.get::<i16, _>("model"));
            let leverage = acc.get::<Option<i64>, _>("leverage").map(i128::from);
            let class_leverage = match acc.get::<Option<String>, _>("leverage_classes") {
                None => broker::ClassLeverage::new(),
                Some(s) => broker::journal::class_leverage_from_text(&s).map_err(|e| {
                    StoreError(format!("счёт {}: плечо по категориям «{s}»: {e}", uid.0))
                })?,
            };
            let fees = broker::Fees {
                markup_bps: acc.get::<i64, _>("markup_bps"),
                commission_bps: acc.get::<i64, _>("commission_bps"),
            };
            let bad_profile = |what: &str, v: &str| {
                StoreError(format!("счёт {}: {what} «{v}» не читается", uid.0))
            };
            let kind_s = acc.get::<String, _>("kind");
            let origin_s = acc.get::<String, _>("origin");
            let cat_s = acc.get::<String, _>("category_at_open");
            let cur_s = acc.get::<String, _>("currency");
            let profile = domain::account::AccountProfile {
                owner: UserId(acc.get::<Option<i64>, _>("owner_user_id").unwrap_or(id_db) as u64),
                kind: domain::account::AccountKind::parse(&kind_s)
                    .ok_or_else(|| bad_profile("род", &kind_s))?,
                origin: domain::account::AccountOrigin::parse(&origin_s)
                    .ok_or_else(|| bad_profile("происхождение", &origin_s))?,
                category_at_open: domain::account::CategoryAtOpen(
                    domain::account::ClientCategory::parse(&cat_s)
                        .ok_or_else(|| bad_profile("категория", &cat_s))?,
                ),
                currency: domain::account::Currency::from_storage(
                    &cur_s,
                    acc.get::<i16, _>("currency_minor_units") as u8,
                )
                .ok_or_else(|| {
                    bad_profile(
                        "валюта",
                        &format!("{cur_s}/{}", acc.get::<i16, _>("currency_minor_units")),
                    )
                })?,
            };

            let positions = sqlx::query(
                "SELECT id, instrument, side, qty, entry, pd, qd, margin, sl, tp, leverage, markup_bps, commission_bps, commission_paid, markup_paid, conv_num, conv_den FROM positions WHERE user_id = $1 ORDER BY id",
            )
            .bind(id_db)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?
            .iter()
            .map(|r: &PgRow| {
                let conv_num = r.get::<i64, _>("conv_num");
                let conv_den = r.get::<i64, _>("conv_den");
                let entry_rate = QuoteRate::new(conv_num, conv_den).ok_or_else(|| {
                    StoreError(format!(
                        "счёт {}: некорректный курс конвертации позиции {conv_num}/{conv_den}",
                        uid.0
                    ))
                })?;
                Ok(Position {
                    id: r.get::<i64, _>("id") as u64,
                    instrument: r.get::<i32, _>("instrument") as u32,
                    side: side_from_db(r.get::<i16, _>("side")),
                    qty: r.get::<i64, _>("qty"),
                    entry: r.get::<i64, _>("entry"),
                    pd: r.get::<i16, _>("pd") as u8,
                    qd: r.get::<i16, _>("qd") as u8,
                    margin: from_numeric(&r.get::<BigDecimal, _>("margin"))?,
                    sl: r.get::<Option<i64>, _>("sl"),
                    tp: r.get::<Option<i64>, _>("tp"),
                    leverage: r.get::<i64, _>("leverage") as i128,
                    fees: broker::PositionFees {
                        markup_bps: r.get::<i64, _>("markup_bps"),
                        commission_bps: r.get::<i64, _>("commission_bps"),
                        commission: from_numeric(&r.get::<BigDecimal, _>("commission_paid"))?,
                        markup: from_numeric(&r.get::<BigDecimal, _>("markup_paid"))?,
                    },
                    entry_rate,
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;

            let pendings = sqlx::query(
                "SELECT id, instrument, side, qty, price, pd, qd, sl, tp FROM pendings WHERE user_id = $1 ORDER BY id",
            )
            .bind(id_db)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?
            .iter()
            .map(|r: &PgRow| PendingOrder {
                id: r.get::<i64, _>("id") as u64,
                instrument: r.get::<i32, _>("instrument") as u32,
                side: side_from_db(r.get::<i16, _>("side")),
                qty: r.get::<i64, _>("qty"),
                price: r.get::<i64, _>("price"),
                pd: r.get::<i16, _>("pd") as u8,
                qd: r.get::<i16, _>("qd") as u8,
                sl: r.get::<Option<i64>, _>("sl"),
                tp: r.get::<Option<i64>, _>("tp"),
            })
            .collect();

            let closed = sqlx::query(
                "SELECT instrument, side, qty, entry, exit, pnl, pd, qd, level, across_gap, commission, markup, market_exit FROM closed_deals WHERE user_id = $1 ORDER BY idx",
            )
            .bind(id_db)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?
            .iter()
            .map(|r: &PgRow| {
                Ok(ClosedDeal {
                    instrument: r.get::<i32, _>("instrument") as u32,
                    side: side_from_db(r.get::<i16, _>("side")),
                    qty: r.get::<i64, _>("qty"),
                    entry: r.get::<i64, _>("entry"),
                    exit: r.get::<i64, _>("exit"),
                    pnl: from_numeric(&r.get::<BigDecimal, _>("pnl"))?,
                    pd: r.get::<i16, _>("pd") as u8,
                    qd: r.get::<i16, _>("qd") as u8,
                    level: r.get::<Option<i64>, _>("level"),
                    across_gap: r.get::<Option<bool>, _>("across_gap"),
                    fees: broker::DealFees {
                        commission: from_numeric(&r.get::<BigDecimal, _>("commission"))?,
                        markup: from_numeric(&r.get::<BigDecimal, _>("markup"))?,
                        market_exit: r.get::<Option<i64>, _>("market_exit"),
                    },
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;

            accounts.push((
                uid,
                AccountSnapshot {
                    profile,
                    balance,
                    next_id,
                    positions,
                    pendings,
                    closed,
                    model,
                    leverage,
                    class_leverage,
                    fees,
                },
            ));
        }

        let mut journals = Vec::new();
        for acc in &acc_rows {
            let uid = UserId(acc.get::<i64, _>("user_id") as u64);
            let rows = sqlx::query(
                "SELECT seq, at_ms, origin, who, reason, incident, kind, prev_hash, hash
                 FROM account_events WHERE user_id = $1 ORDER BY seq",
            )
            .bind(uid.0 as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
            let mut lane = Vec::with_capacity(rows.len());
            for r in &rows {
                lane.push(event_from_row(r)?);
            }
            if !lane.is_empty() {
                journals.push((uid, lane));
            }
        }

        Ok(LoadedState { accounts, journals })
    }

    async fn save_account(
        &self,
        user: UserId,
        snap: &AccountSnapshot,
        events: &[AccountEvent],
        outgoing: &[OutboxRecord],
    ) -> Result<(), StoreError> {
        let id_db = user.0 as i64;
        let mut tx = self.pool.begin().await.map_err(db)?;

        sqlx::query(
            "INSERT INTO accounts (user_id, balance, next_id, model, owner_user_id, kind, origin, category_at_open, currency, currency_minor_units, leverage, markup_bps, commission_bps, leverage_classes)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
             ON CONFLICT (user_id) DO UPDATE SET balance = EXCLUDED.balance, next_id = EXCLUDED.next_id, model = EXCLUDED.model, leverage = EXCLUDED.leverage, markup_bps = EXCLUDED.markup_bps, commission_bps = EXCLUDED.commission_bps, leverage_classes = EXCLUDED.leverage_classes",
        )
        .bind(id_db)
        .bind(to_numeric(snap.balance))
        .bind(snap.next_id as i64)
        .bind(model_to_db(snap.model))
        .bind(snap.profile.owner.0 as i64)
        .bind(snap.profile.kind.tag())
        .bind(snap.profile.origin.tag())
        .bind(snap.profile.category_at_open.0.tag())
        .bind(snap.profile.currency.code())
        .bind(snap.profile.currency.minor_units() as i16)
        .bind(snap.leverage.map(|l| l as i64))
        .bind(snap.fees.markup_bps)
        .bind(snap.fees.commission_bps)
        .bind(
            (!snap.class_leverage.is_empty())
                .then(|| broker::journal::class_leverage_text(&snap.class_leverage)),
        )
        .execute(&mut *tx)
        .await
        .map_err(db)?;

        sqlx::query("DELETE FROM positions WHERE user_id = $1")
            .bind(id_db)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        for p in &snap.positions {
            sqlx::query(
                "INSERT INTO positions (user_id, id, instrument, side, qty, entry, pd, qd, margin, sl, tp, leverage, markup_bps, commission_bps, commission_paid, markup_paid, conv_num, conv_den)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18)",
            )
            .bind(id_db).bind(p.id as i64).bind(p.instrument as i32).bind(side_to_db(p.side))
            .bind(p.qty).bind(p.entry).bind(p.pd as i16).bind(p.qd as i16)
            .bind(to_numeric(p.margin)).bind(p.sl).bind(p.tp).bind(p.leverage as i64)
            .bind(p.fees.markup_bps).bind(p.fees.commission_bps)
            .bind(to_numeric(p.fees.commission)).bind(to_numeric(p.fees.markup))
            .bind(p.entry_rate.num).bind(p.entry_rate.den)
            .execute(&mut *tx).await.map_err(db)?;
        }

        sqlx::query("DELETE FROM pendings WHERE user_id = $1")
            .bind(id_db)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        for p in &snap.pendings {
            sqlx::query(
                "INSERT INTO pendings (user_id, id, instrument, side, qty, price, pd, qd, sl, tp)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            )
            .bind(id_db)
            .bind(p.id as i64)
            .bind(p.instrument as i32)
            .bind(side_to_db(p.side))
            .bind(p.qty)
            .bind(p.price)
            .bind(p.pd as i16)
            .bind(p.qd as i16)
            .bind(p.sl)
            .bind(p.tp)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }

        let have: usize = sqlx::query("SELECT count(*) AS n FROM closed_deals WHERE user_id = $1")
            .bind(id_db)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?
            .get::<i64, _>("n") as usize;
        if snap.closed.len() < have {
            sqlx::query("DELETE FROM closed_deals WHERE user_id = $1")
                .bind(id_db)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        let skip = if snap.closed.len() < have { 0 } else { have };
        for (i, d) in snap.closed.iter().enumerate().skip(skip) {
            sqlx::query(
                "INSERT INTO closed_deals (user_id, idx, instrument, side, qty, entry, exit, pnl, pd, qd, level, across_gap, commission, markup, market_exit)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) ON CONFLICT (user_id, idx) DO NOTHING",
            )
            .bind(id_db).bind(i as i64).bind(d.instrument as i32).bind(side_to_db(d.side))
            .bind(d.qty).bind(d.entry).bind(d.exit).bind(to_numeric(d.pnl))
            .bind(d.pd as i16).bind(d.qd as i16)
            .bind(d.level).bind(d.across_gap)
            .bind(to_numeric(d.fees.commission)).bind(to_numeric(d.fees.markup))
            .bind(d.fees.market_exit)
            .execute(&mut *tx).await.map_err(db)?;
        }

        for e in events {
            let (who, reason, incident) = match e.origin().operator() {
                Some(o) => (Some(o.who()), Some(o.reason()), Some(o.incident())),
                None => (None, None, None),
            };
            sqlx::query(
                "INSERT INTO account_events (user_id, seq, at_ms, origin, who, reason, incident, kind, prev_hash, hash)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            )
            .bind(id_db)
            .bind(e.seq() as i64)
            .bind(e.at_ms())
            .bind(e.origin().tag())
            .bind(who)
            .bind(reason)
            .bind(incident)
            .bind(e.canon())
            .bind(hash_to_db(e.prev()))
            .bind(hash_to_db(e.hash()))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }

        for rec in outgoing {
            sqlx::query(
                "INSERT INTO bus_outbox (event_id, routing_key, payload)
                 VALUES ($1, $2, $3::jsonb) ON CONFLICT (event_id) DO NOTHING",
            )
            .bind(&rec.event_id)
            .bind(&rec.routing_key)
            .bind(&rec.payload)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }

        tx.commit().await.map_err(db)?;
        Ok(())
    }

    async fn claim_outbox(
        &self,
        limit: i64,
        lease_ms: i64,
    ) -> Result<Vec<OutboxClaim>, StoreError> {
        let rows = sqlx::query(
            "UPDATE bus_outbox SET next_attempt_at = now() + make_interval(secs => $2 / 1000.0)
              WHERE id IN (
                SELECT id FROM bus_outbox
                 WHERE published_at IS NULL AND next_attempt_at <= now()
                 ORDER BY id LIMIT $1
                 FOR UPDATE SKIP LOCKED
              )
              RETURNING id, event_id, routing_key, payload::text AS payload, attempts",
        )
        .bind(limit)
        .bind(lease_ms as f64)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut out: Vec<OutboxClaim> = rows
            .iter()
            .map(|r: &PgRow| OutboxClaim {
                id: r.get::<i64, _>("id"),
                event_id: r.get::<String, _>("event_id"),
                routing_key: r.get::<String, _>("routing_key"),
                payload: r.get::<String, _>("payload"),
                attempts: r.get::<i32, _>("attempts"),
            })
            .collect();
        out.sort_by_key(|c| c.id);
        Ok(out)
    }

    async fn mark_published(&self, id: i64) -> Result<(), StoreError> {
        let done = sqlx::query("UPDATE bus_outbox SET published_at = now() WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        if done.rows_affected() == 0 {
            return Err(StoreError(format!(
                "исходящая очередь: строки №{id} нет, пометить отправленной нечего"
            )));
        }
        Ok(())
    }

    async fn mark_failed(
        &self,
        id: i64,
        attempts: i32,
        retry_in_ms: i64,
        error: &str,
    ) -> Result<(), StoreError> {
        let text: String = error.chars().take(500).collect();
        let done = sqlx::query(
            "UPDATE bus_outbox
                SET attempts = $2,
                    next_attempt_at = now() + make_interval(secs => $3 / 1000.0),
                    last_error = $4
              WHERE id = $1",
        )
        .bind(id)
        .bind(attempts)
        .bind(retry_in_ms as f64)
        .bind(&text)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        if done.rows_affected() == 0 {
            return Err(StoreError(format!(
                "исходящая очередь: строки №{id} нет, записать отказ некуда"
            )));
        }
        Ok(())
    }

    async fn outbox_backlog(&self) -> Result<i64, StoreError> {
        let n: i64 = sqlx::query("SELECT count(*) AS n FROM bus_outbox WHERE published_at IS NULL")
            .fetch_one(&self.pool)
            .await
            .map_err(db)?
            .get("n");
        Ok(n)
    }

    async fn identity_of(&self, user: UserId) -> Result<Option<(String, String)>, StoreError> {
        let row = sqlx::query("SELECT tenant, sub FROM identities WHERE user_id = $1")
            .bind(user.0 as i64)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        Ok(row.map(|r| (r.get::<String, _>("tenant"), r.get::<String, _>("sub"))))
    }

    async fn load_site_min_stops(&self) -> Result<Vec<(String, i64)>, StoreError> {
        let rows = sqlx::query("SELECT tenant, min_stop_bps FROM site_settings ORDER BY tenant")
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<String, _>("tenant"),
                    r.get::<i64, _>("min_stop_bps"),
                )
            })
            .collect())
    }

    async fn save_site_min_stop(&self, tenant: &str, bps: i64) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO site_settings (tenant, min_stop_bps) VALUES ($1, $2)
             ON CONFLICT (tenant) DO UPDATE SET min_stop_bps = EXCLUDED.min_stop_bps, updated_at = now()",
        )
        .bind(tenant)
        .bind(bps)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn load_instruments(&self) -> Result<Vec<InstrumentRow>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, symbol, source, provider_symbol, price_decimals, qty_decimals
               FROM instruments ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(instrument_from_row).collect()
    }

    async fn pin_instruments(&self, rows: &[InstrumentRow]) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        for r in rows {
            sqlx::query(
                "INSERT INTO instruments (id, symbol, source, provider_symbol, price_decimals, qty_decimals)
                 VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
            )
            .bind(r.id as i32)
            .bind(&r.symbol)
            .bind(&r.source)
            .bind(&r.provider_symbol)
            .bind(i16::from(r.price_decimals))
            .bind(i16::from(r.qty_decimals))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)?;
        Ok(())
    }

    async fn register_instrument(&self, new: &NewInstrument) -> Result<InstrumentRow, StoreError> {
        let row = sqlx::query(
            "WITH ins AS (
               INSERT INTO instruments (id, symbol, source, provider_symbol, price_decimals, qty_decimals)
               VALUES (nextval('instrument_id_seq'), $1, $2, $3, $4, $5)
               ON CONFLICT (symbol) DO NOTHING
               RETURNING id, symbol, source, provider_symbol, price_decimals, qty_decimals)
             SELECT id, symbol, source, provider_symbol, price_decimals, qty_decimals FROM ins
             UNION ALL
             SELECT id, symbol, source, provider_symbol, price_decimals, qty_decimals
               FROM instruments WHERE symbol = $1
             LIMIT 1",
        )
        .bind(&new.symbol)
        .bind(&new.source)
        .bind(&new.provider_symbol)
        .bind(i16::from(new.price_decimals))
        .bind(i16::from(new.qty_decimals))
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        instrument_from_row(&row)
    }

    fn durable(&self) -> bool {
        true
    }

    fn kind(&self) -> &'static str {
        "postgres"
    }

    async fn resolve_identity(&self, tenant: &str, sub: &str) -> Result<UserId, StoreError> {
        self.resolve_account(tenant, sub, AccountKind::Demo).await
    }

    async fn resolve_account(
        &self,
        tenant: &str,
        sub: &str,
        kind: AccountKind,
    ) -> Result<UserId, StoreError> {
        let row = sqlx::query(
            "INSERT INTO identities (tenant, sub, account_kind) VALUES ($1, $2, $3)
             ON CONFLICT (tenant, sub, account_kind) DO UPDATE SET tenant = EXCLUDED.tenant
             RETURNING user_id",
        )
        .bind(tenant)
        .bind(sub)
        .bind(kind.tag())
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        Ok(UserId(row.get::<i64, _>("user_id") as u64))
    }

    async fn find_account(
        &self,
        tenant: &str,
        sub: &str,
        kind: AccountKind,
    ) -> Result<Option<UserId>, StoreError> {
        let row = sqlx::query(
            "SELECT user_id FROM identities WHERE tenant = $1 AND sub = $2 AND account_kind = $3",
        )
        .bind(tenant)
        .bind(sub)
        .bind(kind.tag())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.map(|r| UserId(r.get::<i64, _>("user_id") as u64)))
    }

    async fn account_kind_of(&self, user: UserId) -> Result<AccountKind, StoreError> {
        let row = sqlx::query("SELECT account_kind FROM identities WHERE user_id = $1")
            .bind(user.0 as i64)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        match row {
            None => Ok(AccountKind::Demo),
            Some(r) => {
                let tag = r.get::<String, _>("account_kind");
                AccountKind::parse(&tag).ok_or_else(|| {
                    StoreError(format!("неизвестный род счёта «{tag}» в identities"))
                })
            }
        }
    }
}
