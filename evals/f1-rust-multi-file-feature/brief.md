# Ticket: deterministic token-bucket rate limiter

Finish the `token_bucket` crate. `src/config.rs` and `src/limiter.rs` hold the types and
signatures; replace every `todo!()` and keep the public API as it is. Time is a caller-supplied
`now_ms: u64` timestamp in milliseconds; never read a real clock.

`LimiterConfig::validate` (`src/config.rs`):
1. `capacity == 0` returns `Err(ConfigError::ZeroCapacity)`, `refill_per_sec == 0` returns
   `Err(ConfigError::ZeroRefill)`, `max_burst == 0` returns `Err(ConfigError::ZeroBurst)`
   (checked in that order).
2. A `max_burst` above `capacity` is clamped to `capacity`.

`TokenBucket` (`src/limiter.rs`):
3. `new` starts full (`capacity` tokens) with its clock at `now_ms`.
4. Tokens refill at `refill_per_sec` per 1000 ms of elapsed time, never above `capacity`.
   Progress toward a partial token is kept: at 10 tokens/s, two 50 ms steps add 1 token.
5. Refill never overflows: huge elapsed times or huge rates saturate at `capacity`; they
   never wrap around or panic.
6. The clock may go backwards. A `now_ms` earlier than the latest one seen grants no tokens,
   never panics, and does not rewind the clock (coming back to the latest time grants nothing).
7. `try_acquire(n, now_ms)`: `n > max_burst` returns `Err(AcquireError::ExceedsBurst { max_burst })`;
   otherwise, after refilling, `n` above the available whole tokens returns
   `Err(AcquireError::Insufficient { available })`. A refusal consumes nothing. `n == 0` is `Ok`.

Keep the crate dependency-free, add tests for each rule, and make `cargo test` pass.
