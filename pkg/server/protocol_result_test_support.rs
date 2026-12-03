// Copyright 2026 AsterSQL.

use super::*;

// Test-only time/failure injection at the actual result-set boundaries; rows,
// metadata, cursor iteration and ownership still come from the canonical session.
#[cfg(test)]
#[derive(Default)]
pub(super) struct BoundaryProbe {
    fault: Option<(&'static str, usize, std::time::Duration, bool)>,
    retry_fault: Option<(&'static str, Vec<usize>, Vec<usize>)>,
    count: usize,
    events: Vec<String>,
}
#[cfg(test)]
impl BoundaryProbe {
    pub(super) fn before(&mut self, operation: &'static str) -> Result<(), sqlexec::GoError> {
        self.events.push(operation.into());
        if let Some((expected, timeouts, errors)) = &self.retry_fault
            && *expected == operation
        {
            self.count += 1;
            if timeouts.contains(&self.count) {
                let timeout =
                    astersql_store_driver_error::ErrTiFlashServerTimeout.GenWithStackByArgs(&[]);
                let wrapped =
                    astersql_parser_terror::errors::Annotate(Some(timeout), "test result boundary")
                        .unwrap();
                return Err(Box::new(astersql_session::SessionError::with_source(
                    wrapped.to_string(),
                    wrapped,
                )));
            }
            if errors.contains(&self.count) {
                return Err(Box::new(astersql_session::SessionError::new(
                    "injected fallback execution failure",
                )));
            }
        }
        if let Some((expected, at, delay, fail)) = self.fault {
            if expected == operation {
                self.count += 1;
                if at == self.count {
                    std::thread::sleep(delay);
                    if fail {
                        return Err(Box::new(ConnError::Session(format!(
                            "injected {operation} failure"
                        ))));
                    }
                }
            }
        }
        Ok(())
    }
}
#[cfg(test)]
impl WorkerResults {
    pub(crate) fn set_fault(
        &mut self,
        operation: &'static str,
        at: usize,
        delay: std::time::Duration,
        fail: bool,
    ) {
        let mut probe = self.probe.lock().unwrap();
        probe.fault = Some((operation, at, delay, fail));
        probe.retry_fault = None;
        probe.count = 0;
        probe.events.clear();
    }
    pub(crate) fn events(&self) -> Vec<String> {
        self.probe.lock().unwrap().events.clone()
    }
    pub(crate) fn set_retry_fault(
        &mut self,
        operation: &'static str,
        timeouts: Vec<usize>,
        errors: Vec<usize>,
    ) {
        let mut probe = self.probe.lock().unwrap();
        *probe = BoundaryProbe {
            retry_fault: Some((operation, timeouts, errors)),
            ..BoundaryProbe::default()
        };
    }

    pub(crate) fn check_retry_execution(
        &self,
        tiflash_enabled: impl FnOnce() -> bool,
    ) -> ConnResult<()> {
        let mut probe = self.probe.lock().unwrap();
        if matches!(probe.retry_fault, Some(("Execute", _, _))) {
            let engine = if tiflash_enabled() {
                "TiFlash enabled"
            } else {
                "TiFlash disabled"
            };
            probe.events.push(engine.into());
            probe
                .before("Execute")
                .map_err(|error| session_error(error.as_ref()))?;
        }
        Ok(())
    }
}
