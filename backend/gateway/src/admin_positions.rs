use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use broker::journal::{Operator, Origin};
use broker::{PosSide, Position, PositionFees, QuoteRate};
use domain::account::AccountKind;

use crate::{bus, fx, marks, money, with_account, AppState};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/internal/sites/:tenant/users/:sub/:kind/positions/:pos_id/amend",
            post(amend_position),
        )
        .route(
            "/internal/sites/:tenant/users/:sub/:kind/positions/:pos_id/close",
            post(close_position),
        )
        .route(
            "/internal/sites/:tenant/users/:sub/:kind/positions/:pos_id/void",
            post(void_position),
        )
        .route(
            "/internal/sites/:tenant/users/:sub/:kind/positions/restore",
            post(restore_position),
        )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PositionSnapDto {
    pub id: u64,
    pub instrument: u32,
    pub symbol: String,
    pub side: String,
    pub qty: i64,
    pub entry: i64,
    pub pd: u8,
    pub qd: u8,
    pub margin_minor: i64,
    pub sl: Option<i64>,
    pub tp: Option<i64>,
    pub leverage: i64,
    pub conv_num: i64,
    pub conv_den: i64,
    pub commission_minor: i64,
    pub markup_minor: i64,
    pub markup_bps: i64,
    pub commission_bps: i64,
    pub volume: f64,
    pub entry_price: f64,
    pub stop_loss: Option<f64>,
    pub take_profit: Option<f64>,
}

fn dec_f64(raw: i64, d: u8) -> f64 {
    (raw as f64) / 10_f64.powi(i32::from(d))
}

fn to_raw_pos(v: f64, d: u8) -> Option<i64> {
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    let scaled = (v * 10_f64.powi(i32::from(d))).round();
    if !scaled.is_finite() || scaled < 1.0 || scaled > (i64::MAX as f64) {
        return None;
    }
    Some(scaled as i64)
}

fn parse_side(s: &str) -> Option<PosSide> {
    match s.trim().to_ascii_lowercase().as_str() {
        "buy" | "long" => Some(PosSide::Long),
        "sell" | "short" => Some(PosSide::Short),
        _ => None,
    }
}

fn side_str(s: PosSide) -> String {
    match s {
        PosSide::Long => "buy".to_string(),
        PosSide::Short => "sell".to_string(),
    }
}

fn snap_dto(st: &AppState, p: &Position) -> PositionSnapDto {
    let symbol = st
        .catalog_get(p.instrument)
        .map(|f| bus::platform_symbol(&f))
        .unwrap_or_else(|| format!("#{}", p.instrument));
    PositionSnapDto {
        id: p.id,
        instrument: p.instrument,
        symbol,
        side: side_str(p.side),
        qty: p.qty,
        entry: p.entry,
        pd: p.pd,
        qd: p.qd,
        margin_minor: p.margin as i64,
        sl: p.sl,
        tp: p.tp,
        leverage: p.leverage as i64,
        conv_num: p.entry_rate.num,
        conv_den: p.entry_rate.den,
        commission_minor: p.fees.commission as i64,
        markup_minor: p.fees.markup as i64,
        markup_bps: p.fees.markup_bps,
        commission_bps: p.fees.commission_bps,
        volume: dec_f64(p.qty, p.qd),
        entry_price: dec_f64(p.entry, p.pd),
        stop_loss: p.sl.map(|v| dec_f64(v, p.pd)),
        take_profit: p.tp.map(|v| dec_f64(v, p.pd)),
    }
}

fn fail(code: StatusCode, error: &str, detail: Option<String>) -> Response {
    let mut body = serde_json::json!({ "error": error });
    if let Some(d) = detail {
        body["detail"] = serde_json::Value::from(d);
    }
    (code, Json(body)).into_response()
}

fn build_operator(operator: &str, reason: &str, tag: &str) -> Result<Operator, Box<Response>> {
    if operator.trim().is_empty() {
        return Err(Box::new(fail(
            StatusCode::BAD_REQUEST,
            "missing_operator",
            None,
        )));
    }
    if reason.trim().is_empty() {
        return Err(Box::new(fail(
            StatusCode::BAD_REQUEST,
            "missing_reason",
            None,
        )));
    }
    Operator::new(operator.trim(), reason.trim(), tag).map_err(|e| {
        Box::new(fail(
            StatusCode::BAD_REQUEST,
            "bad_request",
            Some(e.to_string()),
        ))
    })
}

async fn resolve_existing_user(
    st: &AppState,
    tenant: &str,
    sub: &str,
    kind_s: &str,
) -> Result<domain::account::UserId, Box<Response>> {
    let Some(kind) = AccountKind::parse(kind_s) else {
        return Err(Box::new(fail(
            StatusCode::NOT_FOUND,
            "unknown_account_kind",
            None,
        )));
    };
    let (tenant, sub) = (tenant.trim(), sub.trim());
    if tenant.is_empty() || sub.is_empty() {
        return Err(Box::new(fail(StatusCode::BAD_REQUEST, "bad_account", None)));
    }
    match st.store.find_account(tenant, sub, kind).await {
        Ok(Some(u)) => Ok(u),
        Ok(None) => Err(Box::new(fail(
            StatusCode::NOT_FOUND,
            "account_not_opened",
            None,
        ))),
        Err(e) => {
            eprintln!("[admin_positions] счёт {tenant}/{sub}/{kind_s} не разрешён: {e}");
            Err(Box::new(fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "identity_store_unavailable",
                None,
            )))
        }
    }
}

#[derive(Deserialize)]
struct AmendReq {
    instrument_id: Option<u32>,
    symbol: Option<String>,
    side: Option<String>,
    volume: Option<f64>,
    entry_price: Option<f64>,
    #[serde(default)]
    stop_loss: Option<Option<f64>>,
    #[serde(default)]
    take_profit: Option<Option<f64>>,
    leverage: Option<i64>,
    operator: String,
    reason: String,
}

async fn amend_position(
    State(st): State<AppState>,
    Path((tenant, sub, kind, pos_id)): Path<(String, String, String, u64)>,
    headers: HeaderMap,
    body: Result<Json<AmendReq>, JsonRejection>,
) -> Response {
    if let Err(r) = money::authorize(&st, &headers) {
        return *r;
    }
    let req = match body {
        Ok(Json(r)) => r,
        Err(rej) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "bad_request",
                Some(rej.body_text()),
            )
        }
    };
    let op = match build_operator(
        &req.operator,
        &req.reason,
        &format!("admin-pos-amend:{pos_id}"),
    ) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    let user = match resolve_existing_user(&st, &tenant, &sub, &kind).await {
        Ok(u) => u,
        Err(r) => return *r,
    };

    let current = {
        let b = st.broker.lock().await;
        b.positions(user).into_iter().find(|p| p.id == pos_id)
    };
    let Some(cur) = current else {
        return fail(StatusCode::NOT_FOUND, "unknown_position", None);
    };

    let target_inst_id = if let Some(id) = req.instrument_id {
        id
    } else if let Some(sym) = req
        .symbol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match st
            .catalog_snapshot()
            .into_iter()
            .find(|f| {
                f.symbol.eq_ignore_ascii_case(sym)
                    || f.canonical.eq_ignore_ascii_case(sym)
                    || bus::platform_symbol(f).eq_ignore_ascii_case(sym)
            })
            .map(|f| f.id)
        {
            Some(id) => id,
            None => return fail(StatusCode::BAD_REQUEST, "unknown_instrument", None),
        }
    } else {
        cur.instrument
    };

    let Some(feed_inst) = st.catalog_get(target_inst_id) else {
        return fail(StatusCode::BAD_REQUEST, "unknown_instrument", None);
    };
    let inst_changed = target_inst_id != cur.instrument;
    let pd = feed_inst.price_decimals;
    let qd = feed_inst.qty_decimals;

    let side = match req.side.as_deref() {
        Some(s) => match parse_side(s) {
            Some(parsed) => parsed,
            None => return fail(StatusCode::BAD_REQUEST, "invalid_side", None),
        },
        None => cur.side,
    };

    let qty = match req.volume {
        Some(v) => match to_raw_pos(v, qd) {
            Some(r) => r,
            None => return fail(StatusCode::BAD_REQUEST, "invalid_volume", None),
        },
        None => {
            if inst_changed && qd != cur.qd {
                match to_raw_pos(dec_f64(cur.qty, cur.qd), qd) {
                    Some(r) => r,
                    None => return fail(StatusCode::BAD_REQUEST, "invalid_volume", None),
                }
            } else {
                cur.qty
            }
        }
    };

    let entry = match req.entry_price {
        Some(v) => match to_raw_pos(v, pd) {
            Some(r) => r,
            None => return fail(StatusCode::BAD_REQUEST, "invalid_entry_price", None),
        },
        None => {
            if inst_changed && pd != cur.pd {
                match to_raw_pos(dec_f64(cur.entry, cur.pd), pd) {
                    Some(r) => r,
                    None => return fail(StatusCode::BAD_REQUEST, "invalid_entry_price", None),
                }
            } else {
                cur.entry
            }
        }
    };

    let sl = match req.stop_loss {
        Some(Some(v)) => match to_raw_pos(v, pd) {
            Some(r) => Some(r),
            None => return fail(StatusCode::BAD_REQUEST, "invalid_stop_loss", None),
        },
        Some(None) => None,
        None => {
            if inst_changed {
                cur.sl.and_then(|s| to_raw_pos(dec_f64(s, cur.pd), pd))
            } else {
                cur.sl
            }
        }
    };

    let tp = match req.take_profit {
        Some(Some(v)) => match to_raw_pos(v, pd) {
            Some(r) => Some(r),
            None => return fail(StatusCode::BAD_REQUEST, "invalid_take_profit", None),
        },
        Some(None) => None,
        None => {
            if inst_changed {
                cur.tp.and_then(|t| to_raw_pos(dec_f64(t, cur.pd), pd))
            } else {
                cur.tp
            }
        }
    };

    let m = marks(&st).await;
    let conv = {
        let cat = st.catalog.read().expect("каталог доступен");
        fx::quote_to_usd(&cat, target_inst_id, Some(entry), &m).unwrap_or(if inst_changed {
            QuoteRate::ONE
        } else {
            cur.entry_rate
        })
    };

    let explicit_lev = req.leverage;
    if let Some(l) = explicit_lev {
        if !(1..=broker::MAX_LEVERAGE).contains(&i128::from(l)) {
            return fail(StatusCode::BAD_REQUEST, "invalid_leverage", None);
        }
    }

    let result = with_account(&st, user, Origin::Operator(op), |b| {
        let lev = match explicit_lev {
            Some(l) => i128::from(l),
            None if inst_changed => b.instrument_leverage(user, target_inst_id),
            None => cur.leverage,
        };
        b.admin_amend_position(
            user,
            pos_id,
            target_inst_id,
            side,
            qty,
            entry,
            pd,
            qd,
            sl,
            tp,
            lev,
            conv,
        )
        .map_err(crate::deal_error)
    })
    .await;

    let (before, after) = match result {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };

    let seq = st
        .journals
        .lock()
        .await
        .get(&user)
        .and_then(|j| j.events().last())
        .map(|e| e.seq());
    let balance_minor = st.broker.lock().await.balance(user).unwrap_or(0) as i64;

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "seq": seq,
            "balance_minor": balance_minor,
            "before": snap_dto(&st, &before),
            "after": snap_dto(&st, &after),
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct CloseReq {
    mode: String,
    exit_price: Option<f64>,
    operator: String,
    reason: String,
}

async fn close_position(
    State(st): State<AppState>,
    Path((tenant, sub, kind, pos_id)): Path<(String, String, String, u64)>,
    headers: HeaderMap,
    body: Result<Json<CloseReq>, JsonRejection>,
) -> Response {
    if let Err(r) = money::authorize(&st, &headers) {
        return *r;
    }
    let req = match body {
        Ok(Json(r)) => r,
        Err(rej) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "bad_request",
                Some(rej.body_text()),
            )
        }
    };
    let op = match build_operator(
        &req.operator,
        &req.reason,
        &format!("admin-pos-close:{pos_id}"),
    ) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    let user = match resolve_existing_user(&st, &tenant, &sub, &kind).await {
        Ok(u) => u,
        Err(r) => return *r,
    };

    let current = {
        let b = st.broker.lock().await;
        b.positions(user).into_iter().find(|p| p.id == pos_id)
    };
    let Some(cur) = current else {
        return fail(StatusCode::NOT_FOUND, "unknown_position", None);
    };

    let m = marks(&st).await;
    let exit_raw = match req.mode.trim().to_ascii_lowercase().as_str() {
        "breakeven" | "zero" => cur.entry,
        "market" => {
            let tick = st.tickers.lock().await.get(&cur.instrument).cloned();
            let px = match tick {
                Some(t) => match cur.side {
                    PosSide::Long => {
                        if t.bid > 0 {
                            t.bid
                        } else {
                            t.last
                        }
                    }
                    PosSide::Short => {
                        if t.ask > 0 {
                            t.ask
                        } else {
                            t.last
                        }
                    }
                },
                None => match m.get(&cur.instrument).copied() {
                    Some(v) => v,
                    None => return fail(StatusCode::SERVICE_UNAVAILABLE, "no_market_price", None),
                },
            };
            if px <= 0 {
                return fail(StatusCode::SERVICE_UNAVAILABLE, "no_market_price", None);
            }
            px
        }
        "custom" => match req.exit_price.and_then(|v| to_raw_pos(v, cur.pd)) {
            Some(v) => v,
            None => return fail(StatusCode::BAD_REQUEST, "invalid_exit_price", None),
        },
        _ => return fail(StatusCode::BAD_REQUEST, "invalid_close_mode", None),
    };

    let result = with_account(&st, user, Origin::Operator(op), |b| {
        b.admin_close_position_at(user, pos_id, exit_raw, &m)
            .map_err(crate::deal_error)
    })
    .await;

    let (before, pnl, closed_idx) = match result {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };

    let seq = st
        .journals
        .lock()
        .await
        .get(&user)
        .and_then(|j| j.events().last())
        .map(|e| e.seq());
    let balance_minor = st.broker.lock().await.balance(user).unwrap_or(0) as i64;

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "seq": seq,
            "exit_raw": exit_raw,
            "exit_price": dec_f64(exit_raw, before.pd),
            "pnl_minor": pnl as i64,
            "closed_idx": closed_idx,
            "balance_minor": balance_minor,
            "before": snap_dto(&st, &before),
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct VoidReq {
    operator: String,
    reason: String,
}

async fn void_position(
    State(st): State<AppState>,
    Path((tenant, sub, kind, pos_id)): Path<(String, String, String, u64)>,
    headers: HeaderMap,
    body: Result<Json<VoidReq>, JsonRejection>,
) -> Response {
    if let Err(r) = money::authorize(&st, &headers) {
        return *r;
    }
    let req = match body {
        Ok(Json(r)) => r,
        Err(rej) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "bad_request",
                Some(rej.body_text()),
            )
        }
    };
    let op = match build_operator(
        &req.operator,
        &req.reason,
        &format!("admin-pos-void:{pos_id}"),
    ) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    let user = match resolve_existing_user(&st, &tenant, &sub, &kind).await {
        Ok(u) => u,
        Err(r) => return *r,
    };

    let result = with_account(&st, user, Origin::Operator(op), |b| {
        b.admin_void_position(user, pos_id)
            .map_err(crate::deal_error)
    })
    .await;

    let (before, refund) = match result {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };

    let seq = st
        .journals
        .lock()
        .await
        .get(&user)
        .and_then(|j| j.events().last())
        .map(|e| e.seq());
    let balance_minor = st.broker.lock().await.balance(user).unwrap_or(0) as i64;

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "seq": seq,
            "refund_minor": refund as i64,
            "balance_minor": balance_minor,
            "before": snap_dto(&st, &before),
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct RestoreReq {
    position: PositionSnapDto,
    #[serde(default)]
    balance_delta_minor: i64,
    #[serde(default)]
    remove_closed_idx: Option<usize>,
    operator: String,
    reason: String,
}

async fn restore_position(
    State(st): State<AppState>,
    Path((tenant, sub, kind)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Result<Json<RestoreReq>, JsonRejection>,
) -> Response {
    if let Err(r) = money::authorize(&st, &headers) {
        return *r;
    }
    let req = match body {
        Ok(Json(r)) => r,
        Err(rej) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "bad_request",
                Some(rej.body_text()),
            )
        }
    };
    let pos_id = req.position.id;
    let op = match build_operator(
        &req.operator,
        &req.reason,
        &format!("admin-pos-restore:{pos_id}"),
    ) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    let user = match resolve_existing_user(&st, &tenant, &sub, &kind).await {
        Ok(u) => u,
        Err(r) => return *r,
    };
    let Some(side) = parse_side(&req.position.side) else {
        return fail(StatusCode::BAD_REQUEST, "invalid_side", None);
    };
    let Some(conv) = QuoteRate::new(req.position.conv_num, req.position.conv_den) else {
        return fail(StatusCode::BAD_REQUEST, "invalid_conv", None);
    };
    let pos = Position {
        id: req.position.id,
        instrument: req.position.instrument,
        side,
        qty: req.position.qty,
        entry: req.position.entry,
        pd: req.position.pd,
        qd: req.position.qd,
        margin: i128::from(req.position.margin_minor),
        sl: req.position.sl,
        tp: req.position.tp,
        leverage: i128::from(req.position.leverage),
        fees: PositionFees {
            markup_bps: req.position.markup_bps,
            commission_bps: req.position.commission_bps,
            commission: i128::from(req.position.commission_minor),
            markup: i128::from(req.position.markup_minor),
        },
        entry_rate: conv,
    };
    let balance_delta = i128::from(req.balance_delta_minor);
    let remove_closed_idx = req.remove_closed_idx;

    let result = with_account(&st, user, Origin::Operator(op), |b| {
        b.admin_restore_position(user, pos, balance_delta, remove_closed_idx)
            .map_err(crate::deal_error)
    })
    .await;

    let restored = match result {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };

    let seq = st
        .journals
        .lock()
        .await
        .get(&user)
        .and_then(|j| j.events().last())
        .map(|e| e.seq());
    let balance_minor = st.broker.lock().await.balance(user).unwrap_or(0) as i64;

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "seq": seq,
            "balance_minor": balance_minor,
            "restored": snap_dto(&st, &restored),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::money::TOKEN_HEADER;
    use axum::body::Body;
    use axum::http::Request;
    use broker::journal::{audit, JournalStatus};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const TOKEN: &str = "test-internal-money-token-0123456789abcdef";
    const TENANT: &str = "apex-ru";
    const SUB: &str = "admin-pos-user";

    struct LinkedStore {
        inner: persistence::MemoryStore,
        ids: std::sync::Mutex<Vec<(String, String, AccountKind)>>,
    }

    #[async_trait::async_trait]
    impl persistence::Persistence for LinkedStore {
        async fn init(&self) -> Result<(), persistence::StoreError> {
            self.inner.init().await
        }
        async fn load_all(&self) -> Result<persistence::LoadedState, persistence::StoreError> {
            self.inner.load_all().await
        }
        async fn save_account(
            &self,
            u: UserId,
            s: &broker::AccountSnapshot,
            e: &[broker::journal::AccountEvent],
            o: &[persistence::OutboxRecord],
        ) -> Result<(), persistence::StoreError> {
            self.inner.save_account(u, s, e, o).await
        }
        async fn resolve_account(
            &self,
            t: &str,
            sub: &str,
            kind: AccountKind,
        ) -> Result<UserId, persistence::StoreError> {
            let mut g = self.ids.lock().unwrap();
            let key = (t.to_string(), sub.to_string(), kind);
            if let Some(i) = g.iter().position(|x| x == &key) {
                return Ok(UserId((i + 10) as u64));
            }
            g.push(key);
            Ok(UserId((g.len() + 9) as u64))
        }
        async fn find_account(
            &self,
            t: &str,
            sub: &str,
            kind: AccountKind,
        ) -> Result<Option<UserId>, persistence::StoreError> {
            let g = self.ids.lock().unwrap();
            let key = (t.to_string(), sub.to_string(), kind);
            Ok(g.iter()
                .position(|x| x == &key)
                .map(|i| UserId((i + 10) as u64)))
        }
        async fn identity_of(
            &self,
            u: UserId,
        ) -> Result<Option<(String, String)>, persistence::StoreError> {
            let g = self.ids.lock().unwrap();
            Ok(u.0
                .checked_sub(10)
                .and_then(|i| g.get(i as usize).map(|(t, s, _)| (t.clone(), s.clone()))))
        }
        fn durable(&self) -> bool {
            true
        }
    }

    async fn post_json(
        app: &Router,
        path: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .header(TOKEN_HEADER, TOKEN)
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let val = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, val)
    }

    async fn setup_user_with_position() -> (AppState, Router, UserId, u64) {
        let store = Arc::new(LinkedStore {
            inner: MemoryStore::new(),
            ids: std::sync::Mutex::new(Vec::new()),
        });
        let mut st = build_state_with(store);
        st.internal_money_token = Some(Arc::from(TOKEN));
        st.real_trading_enabled = true;
        st.bus_real_events = true;
        let user = st
            .store
            .resolve_account(TENANT, SUB, AccountKind::Real)
            .await
            .unwrap();
        {
            let mut ts = st.tickers.lock().await;
            ts.insert(
                1,
                feed::Ticker {
                    last: 5_000_000,
                    bid: 4_999_000,
                    ask: 5_001_000,
                    high: 5_100_000,
                    change: 0.0,
                    ..Default::default()
                },
            );
            ts.insert(
                2,
                feed::Ticker {
                    last: 300_000,
                    bid: 299_500,
                    ask: 300_500,
                    high: 310_000,
                    change: 0.0,
                    ..Default::default()
                },
            );
        }
        let prof = AccountProfile {
            kind: AccountKind::Real,
            ..AccountProfile::legacy_demo(user)
        };
        with_account(&st, user, Origin::System, |b| {
            b.open_account_with(user, prof, 0);
            b.deposit(user, 1_000_000);
            Ok(())
        })
        .await
        .unwrap();
        let m = marks(&st).await;
        let pos_id = with_account(&st, user, Origin::Client, |b| {
            b.open(
                user,
                &m,
                1,
                PosSide::Long,
                1000,
                5_000_000,
                2,
                5,
                None,
                None,
            )
            .map_err(crate::deal_error)
        })
        .await
        .unwrap();
        let app = router(st.clone());
        (st, app, user, pos_id)
    }

    async fn assert_reconciled(st: &AppState, user: UserId) {
        let snap = st.broker.lock().await.snapshot(user);
        let js = st.journals.lock().await;
        let j = js.get(&user).expect("журнал существует");
        assert_eq!(audit(j, &snap), JournalStatus::Reconciled);
    }

    #[tokio::test]
    async fn amend_changes_instrument_and_all_fields_and_stays_reconciled() {
        let (st, app, user, pos_id) = setup_user_with_position().await;
        let (status, v) = post_json(
            &app,
            &format!("/internal/sites/{TENANT}/users/{SUB}/real/positions/{pos_id}/amend"),
            serde_json::json!({
                "instrument_id": 2,
                "side": "sell",
                "volume": 0.5,
                "entry_price": 3000.0,
                "stop_loss": 3100.0,
                "take_profit": 2800.0,
                "leverage": 10,
                "operator": "Superadmin",
                "reason": "Исправление ошибочного инструмента"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body={v}");
        assert_eq!(v["after"]["instrument"], 2);
        assert_eq!(v["after"]["side"], "sell");
        assert_eq!(v["after"]["leverage"], 10);
        assert_reconciled(&st, user).await;
    }

    #[tokio::test]
    async fn close_breakeven_and_restore_reopens_position_and_reconciles() {
        let (st, app, user, pos_id) = setup_user_with_position().await;
        let (s1, v1) = post_json(
            &app,
            &format!("/internal/sites/{TENANT}/users/{SUB}/real/positions/{pos_id}/close"),
            serde_json::json!({
                "mode": "breakeven",
                "operator": "Superadmin",
                "reason": "Закрытие в ноль по обращению"
            }),
        )
        .await;
        assert_eq!(s1, StatusCode::OK, "body={v1}");
        assert_eq!(v1["pnl_minor"], 0);
        assert!(st.broker.lock().await.positions(user).is_empty());
        assert_eq!(st.broker.lock().await.closed_deals(user).len(), 1);
        assert_reconciled(&st, user).await;

        let (s2, v2) = post_json(
            &app,
            &format!("/internal/sites/{TENANT}/users/{SUB}/real/positions/restore"),
            serde_json::json!({
                "position": v1["before"],
                "balance_delta_minor": 0,
                "remove_closed_idx": v1["closed_idx"],
                "operator": "Superadmin",
                "reason": "Откат ошибочного закрытия"
            }),
        )
        .await;
        assert_eq!(s2, StatusCode::OK, "body={v2}");
        assert_eq!(st.broker.lock().await.positions(user).len(), 1);
        assert!(st.broker.lock().await.closed_deals(user).is_empty());
        assert_reconciled(&st, user).await;
    }

    #[tokio::test]
    async fn void_and_restore_leaves_zero_closed_deals_and_reconciles() {
        let (st, app, user, pos_id) = setup_user_with_position().await;
        let (s1, v1) = post_json(
            &app,
            &format!("/internal/sites/{TENANT}/users/{SUB}/real/positions/{pos_id}/void"),
            serde_json::json!({
                "operator": "Superadmin",
                "reason": "Аннулирование ошибочной сделки"
            }),
        )
        .await;
        assert_eq!(s1, StatusCode::OK, "body={v1}");
        assert!(st.broker.lock().await.positions(user).is_empty());
        assert!(st.broker.lock().await.closed_deals(user).is_empty());
        assert_reconciled(&st, user).await;

        let (s2, v2) = post_json(
            &app,
            &format!("/internal/sites/{TENANT}/users/{SUB}/real/positions/restore"),
            serde_json::json!({
                "position": v1["before"],
                "balance_delta_minor": -v1["refund_minor"].as_i64().unwrap_or(0),
                "operator": "Superadmin",
                "reason": "Восстановление аннулированной сделки"
            }),
        )
        .await;
        assert_eq!(s2, StatusCode::OK, "body={v2}");
        assert_eq!(st.broker.lock().await.positions(user).len(), 1);
        assert_reconciled(&st, user).await;
    }
}
