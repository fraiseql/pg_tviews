// The innermost level's index, and a depth bound: not level arithmetic.
impl Walker<'_> {
    fn innermost(&self) -> Option<usize> {
        self.levels.len().checked_sub(1)
    }
    fn last(&self) -> usize {
        self.levels.len() - 1
    }
    fn deep(&self) -> bool {
        self.levels.len() >= MAX_DEPTH
    }
}
