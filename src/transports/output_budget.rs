//! Shared output-budget guard for transports.
//!
//! `max_tokens` is a **per-request** output budget, while `max_output_tokens`
//! collected from model catalogs is a **model capability ceiling**. Sending the
//! latter verbatim can leave almost no room for the prompt: e.g. a 943,718 cap
//! on a 1,048,576-token window leaves only 104,858 input tokens, so a request
//! fails as soon as the conversation grows past ~100K tokens.
//!
//! Every transport that sends `max_tokens` must therefore keep
//! `input + max_tokens` inside the resolved context window (with headroom for
//! prompt growth the local `input_tokens_hint` cannot see yet).

/// 窗口余量 clamp 的下限：再小的输出预算会让长 thinking / 工具流直接空交付，
/// 宁可以 400 / stop_reason 的形式把超窗暴露出来，也不发一个必然被截断的预算。
pub(crate) const MIN_OUTPUT_TOKENS_FLOOR: usize = 256;

/// 窗口余量 clamp：`min(cap, window - hint - headroom)`，下限
/// [`MIN_OUTPUT_TOKENS_FLOOR`]。
///
/// `hint` / `window` 任一缺失 → 不 clamp：没有依据就不改用户/采集得到的值。
/// 收紧时打 warn（transport / model / cap / effective）——clamp 改的是线上报文，
/// 必须可观测，禁止静默改用户显式值。
pub(crate) fn clamp_output_to_window(
    cap: u32,
    hint: Option<u32>,
    window: Option<usize>,
    headroom: usize,
    transport: &str,
    model: &str,
) -> u32 {
    let (Some(hint), Some(window)) = (hint, window) else {
        return cap;
    };
    let allowance = window
        .saturating_sub(hint as usize)
        .saturating_sub(headroom)
        .max(MIN_OUTPUT_TOKENS_FLOOR);
    let effective = u32::try_from(allowance).map_or(cap, |a| cap.min(a));
    if effective < cap {
        tracing::warn!(
            "[{}] max_tokens clamped to fit the context window: \
             model={}, cap={}, effective={} (window={}, input_tokens_hint={}, headroom={})",
            transport,
            model,
            cap,
            effective,
            window,
            hint,
            headroom,
        );
    }
    effective
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_uses_window_minus_hint_and_headroom() {
        // Room is plentiful: cap wins.
        assert_eq!(
            clamp_output_to_window(64_000, Some(1_000), Some(200_000), 1_024, "t", "m"),
            64_000
        );
        // min(64000, 200000 - 190000 - 1024 = 8976) -> 8976
        assert_eq!(
            clamp_output_to_window(64_000, Some(190_000), Some(200_000), 1_024, "t", "m"),
            8_976
        );
        // Even a negative remainder keeps the floor instead of zeroing the budget.
        assert_eq!(
            clamp_output_to_window(64_000, Some(200_000), Some(200_000), 1_024, "t", "m"),
            256
        );
        // Missing hint / window: no basis, leave the cap untouched.
        assert_eq!(
            clamp_output_to_window(64_000, None, Some(200_000), 1_024, "t", "m"),
            64_000
        );
        assert_eq!(
            clamp_output_to_window(64_000, Some(1_000), None, 1_024, "t", "m"),
            64_000
        );
    }
}
