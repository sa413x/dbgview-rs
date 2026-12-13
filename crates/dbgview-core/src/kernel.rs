//! Kernel `DbgPrint` capture: the DebugView driver when it is installed, ETW otherwise.

use std::sync::Arc;

use crate::capture::{BatchTx, CaptureError};
use crate::dbgv::DriverCapture;
use crate::etw::EtwCapture;
use crate::ingest::IngestShared;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// Sysinternals `dbgv.sys` ([`crate::dbgv`]).
    Driver,
    /// Private ETW system logger session ([`crate::etw`]).
    Etw,
}

enum Inner {
    Driver(#[allow(dead_code)] DriverCapture),
    Etw(#[allow(dead_code)] EtwCapture),
}

/// A running kernel capture. Dropping it stops the capture.
pub struct KernelCapture {
    inner: Inner,
    driver_error: Option<CaptureError>,
}

impl KernelCapture {
    pub fn start(tx: BatchTx, shared: Arc<IngestShared>) -> Result<Self, CaptureError> {
        match DriverCapture::start(tx.clone(), shared) {
            Ok(d) => Ok(KernelCapture {
                inner: Inner::Driver(d),
                driver_error: None,
            }),
            // ETW needs the same rights.
            Err(CaptureError::AccessDenied) => Err(CaptureError::AccessDenied),
            Err(e) => Ok(KernelCapture {
                inner: Inner::Etw(EtwCapture::start(tx)?),
                driver_error: Some(e),
            }),
        }
    }

    pub fn backend(&self) -> Backend {
        match self.inner {
            Inner::Driver(_) => Backend::Driver,
            Inner::Etw(_) => Backend::Etw,
        }
    }

    /// Why the driver is not used ([`CaptureError::DriverMissing`] when not installed).
    pub fn driver_error(&self) -> Option<&CaptureError> {
        self.driver_error.as_ref()
    }
}
