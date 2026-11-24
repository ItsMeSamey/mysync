//! A batch owns each original before the first option write. Preparation and
//! restoration run synchronously under the caller's exclusive admission guard.
use std::io;

pub(super) trait Original {
    fn option(&self) -> io::Result<u32>;
    fn set(&self, index: u32) -> io::Result<()>;
    fn index(&self) -> u32;
    fn same_interface(&self) -> io::Result<bool>;
}

struct Debt<S> {
    original: S,
    verified: bool,
    restoring: bool,
}

pub(super) struct Batch<S> {
    pending: Vec<Debt<S>>,
    attempted: bool,
}

impl<S: Original> Batch<S> {
    pub(super) fn new() -> Self {
        Self {
            pending: Vec::new(),
            attempted: false,
        }
    }

    pub(super) fn prepare(&mut self, originals: Vec<S>) -> io::Result<()> {
        if self.attempted || originals.is_empty() {
            return Err(io::Error::other("invalid original socket batch"));
        }
        self.attempted = true;
        self.pending
            .try_reserve(originals.len())
            .map_err(io::Error::other)?;
        for original in originals {
            if original.index() == 0 || !original.same_interface()? || original.option()? != 0 {
                return Err(io::Error::other("original interface option unavailable"));
            }
            self.pending.push(Debt {
                original,
                verified: false,
                restoring: false,
            });
            let debt = self
                .pending
                .last_mut()
                .expect("just retained exact original");
            let index = debt.original.index();
            debt.original.set(index)?;
            if debt.original.option()? != index {
                return Err(io::Error::other("interface option readback mismatch"));
            }
            debt.verified = true;
            if !debt.original.same_interface()? {
                return Err(io::Error::other("interface replaced during preparation"));
            }
        }
        for debt in &self.pending {
            if debt.original.option()? != debt.original.index()
                || !debt.original.same_interface()?
            {
                return Err(io::Error::other(
                    "a prepared original changed during the batch",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn restore(&mut self) -> io::Result<bool> {
        // Make progress on independent originals even if another original is foreign.
        let mut first_error = None;
        self.pending.retain_mut(|debt| {
            let restored = (|| -> io::Result<bool> {
                let current = debt.original.option()?;
                if current == 0 {
                    return Ok(!debt.verified || debt.restoring);
                }
                if current != debt.original.index() || !debt.original.same_interface()? {
                    return Ok(false);
                }
                debt.restoring = true;
                debt.original.set(0)?;
                Ok(debt.original.option()? == 0)
            })();
            match restored {
                Ok(done) => !done,
                Err(error) => {
                    first_error.get_or_insert(error);
                    true
                }
            }
        });
        match first_error {
            Some(error) => Err(error),
            None => Ok(self.pending.is_empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    #[derive(Clone)]
    struct Socket {
        option: Rc<Cell<u32>>,
        fail: Rc<Cell<bool>>,
        original: Rc<Cell<bool>>,
        index: u32,
    }
    impl Socket {
        fn new(index: u32) -> Self {
            Self {
                option: Rc::default(),
                fail: Rc::default(),
                original: Rc::new(Cell::new(true)),
                index,
            }
        }
    }
    impl Original for Socket {
        fn option(&self) -> io::Result<u32> {
            Ok(self.option.get())
        }
        fn index(&self) -> u32 {
            self.index
        }
        fn same_interface(&self) -> io::Result<bool> {
            Ok(self.original.get())
        }
        fn set(&self, index: u32) -> io::Result<()> {
            self.option.set(index);
            if self.fail.replace(false) {
                Err(io::Error::other("ambiguous set"))
            } else {
                Ok(())
            }
        }
    }
    #[test]
    fn partial_second_write_preserves_independent_first_and_second_debts() {
        let a = Socket::new(2);
        let b = Socket::new(3);
        b.fail.set(true);
        let mut batch = Batch::new();
        assert!(batch.prepare(vec![a.clone(), b.clone()]).is_err());
        assert_eq!((a.option.get(), b.option.get()), (2, 3));
        a.original.set(false);
        assert!(!batch.restore().unwrap());
        assert_eq!((a.option.get(), b.option.get()), (2, 0));
        a.original.set(true);
        assert!(batch.restore().unwrap());
        assert_eq!(a.option.get(), 0);
    }
    #[test]
    fn unexpected_foreign_zero_keeps_debt_and_ambiguous_own_restore_reconciles() {
        let a = Socket::new(2);
        let mut batch = Batch::new();
        batch.prepare(vec![a.clone()]).unwrap();
        a.option.set(0);
        assert!(!batch.restore().unwrap());
        a.option.set(7);
        assert!(!batch.restore().unwrap());
        assert_eq!(a.option.get(), 7);
        a.option.set(2);
        a.fail.set(true);
        assert!(batch.restore().is_err());
        assert!(batch.restore().unwrap());
    }
}
