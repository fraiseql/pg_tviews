// Each function below counts levels on the plain stack, as main did before the
// CTE fix: scripts/check-level-arith.sh must flag every one.
impl Walker<'_> {
    fn a(&self, levelsup: usize) -> Option<usize> {
        self.levels.len().checked_sub(1 + levelsup)
    }
    fn b(&self, index: usize, var: *mut Var) -> usize {
        self.levels.len() - 1 - index + (*var).varlevelsup as usize
    }
    fn c(&self, var: *mut Var) -> Option<usize> {
        let index = self
            .levels
            .len()
            .checked_sub(1 + (*var).varlevelsup as usize)?;
        Some(index)
    }
    fn d(&self, up: i64) -> i64 {
        let top = i64::try_from(self.levels.len()).unwrap_or(i64::MAX) - 1;
        top - up
    }
}
