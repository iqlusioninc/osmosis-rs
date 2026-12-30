//! Pool-side price protection runs before exact-output taker fees.
//! Poolmanager then checks the entire amount paid, including those fees.
use super::{Int, Result, ensure};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::replay) enum MaximumInput {
    Concentrated,
    Gamm,
    Router,
    // Every path has settled and paid the taker fee.
    Split,
}

impl MaximumInput {
    pub(in crate::replay) fn check(self, actual: &Int, maximum: &Int) -> Result<()> {
        ensure!(actual <= maximum, self);
        Ok(())
    }

    pub(in crate::replay) fn code(self) -> u32 {
        match self {
            // x/gamm registers ErrLimitMaxAmount. The other errors
            // are ordinary Go errors without a registered SDK code.
            Self::Gamm => 6,
            Self::Concentrated | Self::Router | Self::Split => 1,
        }
    }
}

impl std::fmt::Display for MaximumInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("maximum input exceeded")
    }
}

impl std::error::Error for MaximumInput {}

#[derive(Clone, Copy)]
pub(in crate::replay) enum Execution<'a> {
    // Only the last pool of an unsplit route gets the message minimum.
    ExactIn(Option<&'a Int>),
    ExactOut(Option<&'a Int>),
}

impl<'a> Execution<'a> {
    // Only the first pool of an unsplit route receives the signed limit.
    // Later inputs and all split inputs are fixed by the backward plan.
    pub(in crate::replay) fn output(index: usize, maximum: Option<&'a Int>) -> Self {
        Self::ExactOut(if index == 0 { maximum } else { None })
    }

    pub(super) fn below_minimum(self, output: &Int) -> bool {
        matches!(self, Self::ExactIn(Some(limit)) if output < limit)
    }

    pub(super) fn check_pool(self, pool: MaximumInput, net: &Int) -> Result<()> {
        if let Self::ExactOut(Some(limit)) = self {
            pool.check(net, limit)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    #[test]
    fn pool_and_router_compare_separate_amounts() -> Result<()> {
        let max = Int::from_u64(10);
        let paid = Int::from_u64(11);
        for (pool, code) in [(MaximumInput::Concentrated, 1), (MaximumInput::Gamm, 6)] {
            let first = Execution::output(0, Some(&max));
            first.check_pool(pool, &max)?;
            let err = first
                .check_pool(pool, &paid)
                .err()
                .context("expected a pool limit error")?;
            assert_eq!(err.downcast_ref(), Some(&pool));
            assert_eq!(pool.code(), code);
            Execution::output(1, Some(&max)).check_pool(pool, &paid)?;
            Execution::output(0, None).check_pool(pool, &paid)?;
            Execution::ExactIn(None).check_pool(pool, &paid)?;
        }
        let err = MaximumInput::Router
            .check(&paid, &max)
            .err()
            .context("expected a router limit error")?;
        assert_eq!(err.downcast_ref(), Some(&MaximumInput::Router));
        assert_eq!(MaximumInput::Router.code(), 1);
        Ok(())
    }
}
