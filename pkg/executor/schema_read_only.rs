// Copyright 2026 AsterSQL.

/// A fresh batch transaction must be activated before checking the published
/// database flag. Only activation errors acquire the batch failure wrapper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaWriteError<E> {
    Activation(E),
    ReadOnly(E),
}

impl<E> SchemaWriteError<E> {
    pub fn into_batch_error(self, wrap: impl FnOnce(E) -> E) -> E {
        match self {
            Self::Activation(error) => wrap(error),
            Self::ReadOnly(error) => error,
        }
    }
}
