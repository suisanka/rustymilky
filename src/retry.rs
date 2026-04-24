use std::{error::Error as StdError, time::Duration};

#[derive(Debug, Clone, PartialEq, Default)]
/// 描述一次重试流程应采用的策略。
pub enum RetryOptions {
  /// 禁用重试。
  #[default]
  Disabled,
  /// 使用固定延迟进行重试。
  Constant {
    /// 每次重试前等待的固定时长。
    delay: Duration,
    /// 最多重试次数；`None` 表示无限重试。
    max_retries: Option<usize>,
  },
  /// 使用指数退避进行重试。
  Exponential {
    /// 第一次重试前的等待时长。
    initial_delay: Duration,
    /// 每次重试相对于上一次延迟的倍率。
    factor: f64,
    /// 延迟上限；`None` 表示不限制。
    max_delay: Option<Duration>,
    /// 最多重试次数；`None` 表示无限重试。
    max_retries: Option<usize>,
  },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// 一次即将执行的重试决策。
pub(crate) struct RetryDecision {
  /// 当前是第几次重试，起始值为 `1`。
  pub(crate) attempt: usize,
  /// 本次重试前需要等待的时长。
  pub(crate) delay: Duration,
}

#[derive(Debug, Clone)]
/// 根据 [`RetryOptions`] 逐步生成重试决策的状态机。
pub(crate) struct RetryState {
  options: RetryOptions,
  attempts: usize,
  last_delay: Option<Duration>,
  server_delay: Option<Duration>,
}

impl RetryState {
  pub(crate) fn new(options: RetryOptions) -> Self {
    Self {
      options,
      attempts: 0,
      last_delay: None,
      server_delay: None,
    }
  }

  pub(crate) fn next(&mut self) -> Option<RetryDecision> {
    match &self.options {
      RetryOptions::Disabled => None,
      RetryOptions::Constant { delay, max_retries } => {
        let attempt = self.attempts + 1;
        if max_retries.is_some_and(|max_retries| attempt > max_retries) {
          return None;
        }

        let actual_delay = self.server_delay.unwrap_or(*delay);

        self.attempts = attempt;
        self.last_delay = Some(actual_delay);

        Some(RetryDecision {
          attempt,
          delay: actual_delay,
        })
      }
      RetryOptions::Exponential {
        initial_delay,
        factor,
        max_delay,
        max_retries,
      } => {
        let attempt = self.attempts + 1;
        if max_retries.is_some_and(|max_retries| attempt > max_retries) {
          return None;
        }

        let delay = if attempt == 1 {
          *initial_delay
        } else {
          self.last_delay.unwrap_or(*initial_delay).mul_f64(*factor)
        };
        let delay = max_delay.map_or(delay, |max_delay| delay.min(max_delay));
        let delay = self.server_delay.unwrap_or(delay);

        self.attempts = attempt;
        self.last_delay = Some(delay);

        Some(RetryDecision { attempt, delay })
      }
    }
  }

  pub(crate) fn reset(&mut self) {
    self.attempts = 0;
    self.last_delay = None;
  }

  pub(crate) fn set_server_suggested_delay(&mut self, delay: Duration) {
    match &self.options {
      RetryOptions::Disabled => {}
      RetryOptions::Constant { .. } | RetryOptions::Exponential { .. } => {
        self.server_delay = Some(delay);
      }
    }
  }
}

pub(crate) fn is_retryable_request_error(error: &reqwest::Error) -> bool {
  error.is_timeout() || error.is_connect() || source_contains_io_error(error)
}

fn source_contains_io_error(error: &reqwest::Error) -> bool {
  let mut source = error.source();

  while let Some(current) = source {
    if current.downcast_ref::<std::io::Error>().is_some() {
      return true;
    }
    source = current.source();
  }

  false
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn retry_state_resets_after_successful_connection() {
    let mut retry_state = RetryState::new(RetryOptions::Exponential {
      initial_delay: Duration::from_millis(50),
      factor: 2.0,
      max_delay: Some(Duration::from_millis(200)),
      max_retries: Some(3),
    });

    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 1,
        delay: Duration::from_millis(50),
      })
    );
    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 2,
        delay: Duration::from_millis(100),
      })
    );

    retry_state.reset();

    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 1,
        delay: Duration::from_millis(50),
      })
    );
  }

  #[test]
  fn retry_state_applies_server_suggested_delay() {
    let mut retry_state = RetryState::new(RetryOptions::Constant {
      delay: Duration::from_millis(50),
      max_retries: Some(2),
    });

    retry_state.set_server_suggested_delay(Duration::from_millis(10));

    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 1,
        delay: Duration::from_millis(10),
      })
    );
    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 2,
        delay: Duration::from_millis(10),
      })
    );
    assert_eq!(retry_state.next(), None);
  }

  #[test]
  fn server_suggested_delay_persists_after_reset() {
    let mut retry_state = RetryState::new(RetryOptions::Exponential {
      initial_delay: Duration::from_millis(50),
      factor: 2.0,
      max_delay: Some(Duration::from_millis(200)),
      max_retries: Some(3),
    });

    retry_state.set_server_suggested_delay(Duration::from_millis(300));

    // After reset, server delay should still be used
    retry_state.reset();
    assert_eq!(
      retry_state.next(),
      Some(RetryDecision {
        attempt: 1,
        delay: Duration::from_millis(300),
      })
    );
  }
}
