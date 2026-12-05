// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest acceleration structure objects, independent of native backend handles.

use super::{GraphicsBackendId, GraphicsContext};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use xenora_ref::raytracing::{
    Backend, Instance, Ray, RayHit, RaytracingError, SoftwareBackend, TraceOptions,
    TriangleGeometry,
};

const MAX_LIVE_STRUCTURES: usize = 128;
static NEXT_HANDLE: AtomicU64 = AtomicU64::new(0x5254_0000_0000_0001);

struct Structure {
    backend_handle: u64,
    native: bool,
    // None for BLAS; Some for TLAS, including every retained BLAS handle.
    dependencies: Option<Vec<u64>>,
}

#[derive(Default)]
pub(super) struct RaytracingState {
    software: SoftwareBackend,
    native: Option<Box<dyn Backend>>,
    objects: HashMap<u64, Structure>,
}

impl GraphicsContext {
    /// Install the native raytracing backend before any structures are created.
    pub fn set_raytracing_backend(
        &mut self,
        backend: impl Backend + 'static,
    ) -> Result<(), RaytracingError> {
        if !self.raytracing.objects.is_empty() {
            return Err(RaytracingError::Lifetime);
        }
        self.raytracing.native = Some(Box::new(backend));
        Ok(())
    }

    fn native_raytracing_required(&self) -> bool {
        self.current_backend_id() == GraphicsBackendId::MetalNative
            || self.frame_backend_kind() == super::frame::BackendKind::MetalNative
    }

    fn raytracing_backend(&self) -> Result<&dyn Backend, RaytracingError> {
        let backend: &dyn Backend = if self.native_raytracing_required() {
            self.raytracing
                .native
                .as_deref()
                .ok_or(RaytracingError::UnsupportedHardware)?
        } else {
            &self.raytracing.software
        };
        if !backend.supported() {
            return Err(RaytracingError::UnsupportedHardware);
        }
        Ok(backend)
    }

    fn raytracing_backend_mut(&mut self) -> Result<&mut dyn Backend, RaytracingError> {
        // Refuse switching the execution mode while objects of the other backend live.
        self.check_raytracing_mode()?;
        let backend: &mut dyn Backend = if self.native_raytracing_required() {
            self.raytracing
                .native
                .as_deref_mut()
                .ok_or(RaytracingError::UnsupportedHardware)?
        } else {
            &mut self.raytracing.software
        };
        if !backend.supported() {
            return Err(RaytracingError::UnsupportedHardware);
        }
        Ok(backend)
    }

    fn check_raytracing_mode(&self) -> Result<(), RaytracingError> {
        let native_required = self.native_raytracing_required();
        if self
            .raytracing
            .objects
            .values()
            .any(|structure| structure.native != native_required)
        {
            return Err(RaytracingError::Lifetime);
        }
        Ok(())
    }

    pub fn raytracing_supported(&self) -> bool {
        self.check_raytracing_mode().is_ok() && self.raytracing_backend().is_ok()
    }

    fn reserve_raytracing_handle(&self) -> Result<u64, RaytracingError> {
        if self.raytracing.objects.len() >= MAX_LIVE_STRUCTURES {
            return Err(RaytracingError::ResourceLimit(
                "live acceleration structures".into(),
            ));
        }
        NEXT_HANDLE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                (value < 0x5254_ffff_ffff_ffff).then_some(value + 1)
            })
            .map_err(|_| RaytracingError::ResourceLimit("acceleration structure handles".into()))
    }

    fn raytracing_insert(
        &mut self,
        guest_handle: u64,
        backend_handle: u64,
        dependencies: Option<Vec<u64>>,
    ) {
        let native = self.native_raytracing_required();
        self.raytracing.objects.insert(
            guest_handle,
            Structure {
                backend_handle,
                dependencies,
                native,
            },
        );
    }

    fn raytracing_object(&self, handle: u64, tlas: bool) -> Result<&Structure, RaytracingError> {
        self.raytracing
            .objects
            .get(&handle)
            .filter(|structure| structure.dependencies.is_some() == tlas)
            .ok_or(RaytracingError::InvalidHandle)
    }

    fn raytracing_blas_handles(&self, handles: &[u64]) -> Result<Vec<u64>, RaytracingError> {
        handles
            .iter()
            .map(|&handle| Ok(self.raytracing_object(handle, false)?.backend_handle))
            .collect()
    }

    pub fn raytracing_create_blas(
        &mut self,
        geometry: &TriangleGeometry<'_>,
    ) -> Result<u64, RaytracingError> {
        let guest_handle = self.reserve_raytracing_handle()?;
        let backend_handle = self.raytracing_backend_mut()?.create_blas(geometry)?;
        self.raytracing_insert(guest_handle, backend_handle, None);
        Ok(guest_handle)
    }

    pub fn raytracing_create_tlas(
        &mut self,
        structures: &[u64],
        instances: &[Instance],
    ) -> Result<u64, RaytracingError> {
        let backend_handles = self.raytracing_blas_handles(structures)?;
        let guest_handle = self.reserve_raytracing_handle()?;
        let backend_handle = self
            .raytracing_backend_mut()?
            .create_tlas(&backend_handles, instances)?;
        self.raytracing_insert(guest_handle, backend_handle, Some(structures.to_vec()));
        Ok(guest_handle)
    }

    pub fn raytracing_update_tlas(
        &mut self,
        handle: u64,
        structures: &[u64],
        instances: &[Instance],
    ) -> Result<(), RaytracingError> {
        let backend_handle = self.raytracing_object(handle, true)?.backend_handle;
        let backend_handles = self.raytracing_blas_handles(structures)?;
        self.raytracing_backend_mut()?
            .update_tlas(backend_handle, &backend_handles, instances)?;
        self.raytracing
            .objects
            .get_mut(&handle)
            .expect("validated handle")
            .dependencies = Some(structures.to_vec());
        Ok(())
    }

    pub fn raytracing_trace(
        &self,
        handle: u64,
        rays: &[Ray],
        options: TraceOptions,
    ) -> Result<Vec<Option<RayHit>>, RaytracingError> {
        self.check_raytracing_mode()?;
        let backend_handle = self.raytracing_object(handle, true)?.backend_handle;
        self.raytracing_backend()?
            .trace(backend_handle, rays, options)
    }

    pub fn raytracing_destroy(&mut self, handle: u64) -> Result<(), RaytracingError> {
        let structure = self
            .raytracing
            .objects
            .get(&handle)
            .ok_or(RaytracingError::InvalidHandle)?;
        let backend_handle = structure.backend_handle;
        if self.raytracing.objects.values().any(|other| {
            other
                .dependencies
                .as_ref()
                .is_some_and(|dependencies| dependencies.contains(&handle))
        }) {
            return Err(RaytracingError::Lifetime);
        }
        // Allow cleanup even if the caller has changed the requested execution mode.
        let backend: &mut dyn Backend = if structure.native {
            self.raytracing
                .native
                .as_deref_mut()
                .ok_or(RaytracingError::UnsupportedHardware)?
        } else {
            &mut self.raytracing.software
        };
        backend.destroy(backend_handle)?;
        self.raytracing.objects.remove(&handle);
        Ok(())
    }
}
