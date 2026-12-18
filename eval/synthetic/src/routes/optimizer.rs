use std::time::Duration;

/// The optimizer stops here and returns its best plan so far.
pub const TIMEOUT: Duration = Duration::from_secs(20);
pub const SPLIT_ABOVE_STOPS: usize = 300;
