// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit, authored local COM server for one original scalar interface.
//! The socket and value format are Xenora protocols, not Microsoft ORPC/NDR.

use super::ServicesState;
use super::com::{ApartmentIdentity, CO_E_NOTINITIALIZED};
use super::com_provider::{ActivationRequest, ActivationResult, ComProvider};
use crate::com_rpc::{RpcClient, RpcError, RpcServer, RpcTransportConfig, local_pair};
use crate::com_wire::{
    WireDirection, WireParameter, WireValue, decode_parameters, encode_parameters,
};
use crate::cpu::ExitReason;
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::{GuestMemory, MemoryError, MemoryPermissions};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const MODULE: &str = "xenora_com_local.dll";
const IID_UNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IID_FACTORY: [u8; 16] = [1, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_POINTER: i32 = 0x8000_4003u32 as i32;
const E_OUTOFMEMORY: i32 = 0x8007_000eu32 as i32;
const E_FAIL: i32 = 0x8000_4005u32 as i32;
const CLASS_E_NOAGGREGATION: i32 = 0x8004_0110u32 as i32;
const RPC_E_DISCONNECTED: i32 = 0x8001_0108u32 as i32;
const RPC_E_WRONG_THREAD: i32 = 0x8001_010eu32 as i32;
const RPC_E_TIMEOUT: i32 = 0x8001_011fu32 as i32;
const RPC_E_SERVERCALL_RETRYLATER: i32 = 0x8001_010au32 as i32;
const LIMIT: usize = 256;

fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}
fn parameter(value: WireValue) -> WireParameter {
    WireParameter::new(WireDirection::Input, value)
}
fn failed(hr: i32) -> Vec<WireParameter> {
    vec![parameter(WireValue::HResult(hr))]
}
fn wire_result(result: Result<Vec<WireParameter>, i32>) -> Result<Vec<u8>, Vec<u8>> {
    encode_parameters(&result.unwrap_or_else(failed)).map_err(|_| Vec::new())
}
fn values(bytes: &[u8]) -> Result<Vec<WireValue>, i32> {
    decode_parameters(bytes)
        .map_err(|_| E_FAIL)
        .map(|items| items.into_iter().map(|p| p.value).collect())
}
fn rpc_error(error: &RpcError) -> i32 {
    match error {
        RpcError::Timeout => RPC_E_TIMEOUT,
        RpcError::ServerBusy => RPC_E_SERVERCALL_RETRYLATER,
        RpcError::Disconnected | RpcError::Shutdown | RpcError::Closed | RpcError::Cancelled => {
            RPC_E_DISCONNECTED
        }
        _ => E_FAIL,
    }
}

#[derive(Default)]
struct ServerObjects {
    next: u64,
    live: BTreeMap<u64, ()>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Factory,
    Value,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScalarContract {
    Value,
    BytePair,
}
struct Proxy {
    kind: Kind,
    remote: u64,
    references: u32,
    apartment: ApartmentIdentity,
}
#[derive(Default)]
struct Proxies {
    heap: Option<u64>,
    methods: Option<[u64; 8]>,
    objects: BTreeMap<u64, Proxy>,
    locks: u32,
}

/// Host-owned provider for an original `IValue::Invoke(UINT32, UINT32*)` contract.
/// A class and interface must be explicitly registered for each guest session.
pub struct LocalValueServer {
    state: Arc<ServicesState>,
    iid: [u8; 16],
    proxy_clsid: [u8; 16],
    contract: ScalarContract,
    client: RpcClient,
    server: Mutex<RpcServer>,
    server_objects: Arc<Mutex<ServerObjects>>,
    proxies: Mutex<Proxies>,
}

impl LocalValueServer {
    fn call(&self, arguments: &[WireValue]) -> Result<Vec<WireValue>, i32> {
        let request: Vec<_> = arguments.iter().cloned().map(parameter).collect();
        let bytes = encode_parameters(&request).map_err(|_| E_FAIL)?;
        let response = self.client.call(&bytes).map_err(|e| rpc_error(&e))?;
        let mut values = values(&response)?;
        if values.is_empty() {
            return Err(E_FAIL);
        }
        match values.remove(0) {
            WireValue::HResult(hr) if hr < 0 => Err(hr),
            WireValue::HResult(0) => Ok(values),
            _ => Err(E_FAIL),
        }
    }

    fn allocation(
        &self,
        memory: &mut GuestMemory,
        kind: Kind,
        remote: u64,
        apartment: ApartmentIdentity,
    ) -> Result<u64, i32> {
        let mut proxies = self.proxies.lock().expect("local COM proxies");
        if proxies.objects.len() >= LIMIT {
            return Err(E_OUTOFMEMORY);
        }
        let methods = proxies.methods.ok_or(E_FAIL)?;
        let slots = match (kind, self.contract) {
            (Kind::Factory, _) => 5,
            (Kind::Value, ScalarContract::Value) => 6,
            (Kind::Value, ScalarContract::BytePair) => 8,
        };
        for &method in &methods[..slots] {
            if memory.fetch_instruction_byte(method).is_err()
                && memory
                    .map_region_with_data(method, 1, MemoryPermissions::READ_EXECUTE, &[0xcc])
                    .is_err()
            {
                return Err(E_FAIL);
            }
        }
        let heap = match proxies.heap.filter(|h| memory.has_heap(*h)) {
            Some(heap) => heap,
            None => {
                let heap = memory.create_private_heap(0).ok_or(E_OUTOFMEMORY)?;
                proxies.heap = Some(heap);
                heap
            }
        };
        let address = memory
            .map_heap_allocation(heap, 48)
            .map_err(|_| E_OUTOFMEMORY)?;
        let mut bytes = [0u8; 48];
        bytes[..8].copy_from_slice(&(address + 8).to_le_bytes());
        for (i, method) in methods[..3].iter().enumerate() {
            bytes[8 + 8 * i..16 + 8 * i].copy_from_slice(&method.to_le_bytes());
        }
        match kind {
            Kind::Factory => {
                bytes[32..40].copy_from_slice(&methods[3].to_le_bytes());
                bytes[40..48].copy_from_slice(&methods[4].to_le_bytes());
            }
            Kind::Value => match self.contract {
                ScalarContract::Value => {
                    bytes[32..40].copy_from_slice(&methods[5].to_le_bytes());
                }
                ScalarContract::BytePair => {
                    bytes[32..40].copy_from_slice(&methods[6].to_le_bytes());
                    bytes[40..48].copy_from_slice(&methods[7].to_le_bytes());
                }
            },
        }
        if memory.write_bytes(address, &bytes).is_err() {
            memory.release_heap_allocation(heap, address);
            return Err(E_OUTOFMEMORY);
        }
        proxies.objects.insert(
            address,
            Proxy {
                kind,
                remote,
                references: 1,
                apartment,
            },
        );
        Ok(address)
    }

    fn retire_inactive(&self, memory: &mut GuestMemory) {
        let active = self.state.com().active_identities();
        let mut proxies = self.proxies.lock().expect("local COM proxies");
        let retired: Vec<_> = proxies
            .objects
            .iter()
            .filter(|(_, p)| !active.contains(&p.apartment))
            .map(|(&address, p)| (address, p.remote))
            .collect();
        for (address, remote) in retired {
            if remote != 0 {
                let _ = self.call(&[WireValue::U32(3), WireValue::U64(remote)]);
            }
            if let Some(heap) = proxies.heap {
                memory.release_heap_allocation(heap, address);
            }
            proxies.objects.remove(&address);
        }
    }

    fn identity(&self, memory: &mut GuestMemory, teb: u64) -> Option<ApartmentIdentity> {
        self.retire_inactive(memory);
        self.state.com().identity(teb)
    }

    fn checked(
        &self,
        memory: &mut GuestMemory,
        teb: u64,
        pointer: u64,
    ) -> Result<(Kind, u64), i32> {
        let apartment = self.identity(memory, teb).ok_or(CO_E_NOTINITIALIZED)?;
        let proxies = self.proxies.lock().expect("local COM proxies");
        let proxy = proxies.objects.get(&pointer).ok_or(RPC_E_DISCONNECTED)?;
        if proxy.apartment != apartment {
            return Err(RPC_E_WRONG_THREAD);
        }
        Ok((proxy.kind, proxy.remote))
    }

    fn create_value(
        &self,
        memory: &mut GuestMemory,
        apartment: ApartmentIdentity,
    ) -> Result<u64, i32> {
        let result = self.call(&[WireValue::U32(1)])?;
        let [WireValue::U64(remote)] = result.as_slice() else {
            return Err(E_FAIL);
        };
        match self.allocation(memory, Kind::Value, *remote, apartment) {
            Ok(pointer) => Ok(pointer),
            Err(hr) => {
                let _ = self.call(&[WireValue::U32(3), WireValue::U64(*remote)]);
                Err(hr)
            }
        }
    }

    /// Stop serving new requests. Existing guest proxies then return a
    /// disconnection HRESULT on method invocation.
    pub fn disconnect(&self) {
        self.server.lock().expect("local COM server").shutdown();
        self.server_objects
            .lock()
            .expect("local COM server objects")
            .live
            .clear();
    }
    /// Number of live guest proxies, for session lifecycle diagnostics.
    pub fn live_proxies(&self) -> usize {
        self.proxies
            .lock()
            .expect("local COM proxies")
            .objects
            .len()
    }

    /// Number of remote objects held by this authored server.
    pub fn live_remote_objects(&self) -> usize {
        self.server_objects
            .lock()
            .expect("local COM server objects")
            .live
            .len()
    }
}

impl ComProvider for LocalValueServer {
    fn retire_inactive(&self, memory: &mut GuestMemory) -> Result<(), ExitReason> {
        LocalValueServer::retire_inactive(self, memory);
        Ok(())
    }

    fn activate(
        &self,
        request: ActivationRequest,
        memory: &mut GuestMemory,
    ) -> Result<ActivationResult, ExitReason> {
        if self.state.com().proxy_stub_clsid(&self.iid) != Some(self.proxy_clsid) {
            return Ok(ActivationResult::Failed(E_NOINTERFACE));
        }
        if request.outer != 0 {
            return Ok(ActivationResult::Failed(CLASS_E_NOAGGREGATION));
        }
        let kind = if request.factory {
            Kind::Factory
        } else {
            Kind::Value
        };
        if request.iid != IID_UNKNOWN
            && !(kind == Kind::Factory && request.iid == IID_FACTORY)
            && !(kind == Kind::Value && request.iid == self.iid)
        {
            return Ok(ActivationResult::Failed(E_NOINTERFACE));
        }
        let Some(apartment) = self.identity(memory, request.teb) else {
            return Ok(ActivationResult::Failed(CO_E_NOTINITIALIZED));
        };
        let pointer = if kind == Kind::Factory {
            self.allocation(memory, kind, 0, apartment)
        } else {
            self.create_value(memory, apartment)
        };
        Ok(match pointer {
            Ok(pointer) => ActivationResult::Interface(pointer),
            Err(hr) => ActivationResult::Failed(hr),
        })
    }

    fn activate_multiple(
        &self,
        request: ActivationRequest,
        iids: &[[u8; 16]],
        memory: &mut GuestMemory,
    ) -> Result<Option<Vec<ActivationResult>>, ExitReason> {
        if self.state.com().proxy_stub_clsid(&self.iid) != Some(self.proxy_clsid) {
            return Ok(Some(
                iids.iter()
                    .map(|_| ActivationResult::Failed(E_NOINTERFACE))
                    .collect(),
            ));
        }
        if request.outer != 0 {
            return Ok(Some(
                iids.iter()
                    .map(|_| ActivationResult::Failed(CLASS_E_NOAGGREGATION))
                    .collect(),
            ));
        }
        let supported = iids
            .iter()
            .filter(|iid| **iid == IID_UNKNOWN || **iid == self.iid)
            .count();
        if supported == 0 {
            return Ok(Some(
                iids.iter()
                    .map(|_| ActivationResult::Failed(E_NOINTERFACE))
                    .collect(),
            ));
        }
        let Some(apartment) = self.identity(memory, request.teb) else {
            return Ok(Some(
                iids.iter()
                    .map(|_| ActivationResult::Failed(CO_E_NOTINITIALIZED))
                    .collect(),
            ));
        };
        let pointer = match self.create_value(memory, apartment) {
            Ok(pointer) => pointer,
            Err(hr) => {
                return Ok(Some(
                    iids.iter().map(|_| ActivationResult::Failed(hr)).collect(),
                ));
            }
        };
        self.proxies
            .lock()
            .expect("local COM proxies")
            .objects
            .get_mut(&pointer)
            .expect("created proxy")
            .references = supported as u32;
        Ok(Some(
            iids.iter()
                .map(|iid| {
                    if *iid == IID_UNKNOWN || *iid == self.iid {
                        ActivationResult::Interface(pointer)
                    } else {
                        ActivationResult::Failed(E_NOINTERFACE)
                    }
                })
                .collect(),
        ))
    }
}

fn handle_request(
    bytes: Vec<u8>,
    objects: &Mutex<ServerObjects>,
    handler: &(dyn Fn(u32) -> Result<u32, i32> + Send + Sync),
) -> Result<Vec<u8>, Vec<u8>> {
    let result = (|| {
        let args = values(&bytes)?;
        match args.as_slice() {
            [WireValue::U32(1)] => {
                let mut objects = objects.lock().expect("local COM server objects");
                if objects.live.len() >= LIMIT {
                    return Err(E_OUTOFMEMORY);
                }
                let next = objects.next.checked_add(1).ok_or(E_OUTOFMEMORY)?;
                objects.next = next;
                objects.live.insert(next, ());
                Ok(vec![
                    parameter(WireValue::HResult(0)),
                    parameter(WireValue::U64(next)),
                ])
            }
            [WireValue::U32(3), WireValue::U64(id)] => {
                let removed = objects
                    .lock()
                    .expect("local COM server objects")
                    .live
                    .remove(id);
                if removed.is_none() {
                    return Err(RPC_E_DISCONNECTED);
                }
                Ok(failed(0))
            }
            [WireValue::U32(4), WireValue::U64(id), WireValue::U32(input)] => {
                let objects = objects.lock().expect("local COM server objects");
                if !objects.live.contains_key(id) {
                    return Err(RPC_E_DISCONNECTED);
                }
                let output = handler(*input)?;
                drop(objects);
                Ok(vec![
                    parameter(WireValue::HResult(0)),
                    parameter(WireValue::U32(output)),
                ])
            }
            _ => Err(E_FAIL),
        }
    })();
    wire_result(result)
}

/// Register one explicitly admitted local class and its original scalar ABI.
/// The returned owner may disconnect or inspect the server. No private CLSID
/// or interface is registered by default.
pub fn install_value_server<F>(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    clsid: [u8; 16],
    iid: [u8; 16],
    proxy_clsid: [u8; 16],
    config: RpcTransportConfig,
    handler: F,
) -> Result<Arc<LocalValueServer>, RpcError>
where
    F: Fn(u32) -> Result<u32, i32> + Send + Sync + 'static,
{
    install_scalar_server(
        registry,
        state,
        clsid,
        iid,
        proxy_clsid,
        config,
        ScalarContract::Value,
        handler,
    )
}

/// Original authored interface: IUnknown followed by two methods of the
/// form HRESULT Method(INT8 *out). The callback receives slot 3 or 4.
/// No service-specific meaning is assigned to either output byte.
pub fn install_byte_pair_server<F>(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    clsid: [u8; 16],
    iid: [u8; 16],
    proxy_clsid: [u8; 16],
    config: RpcTransportConfig,
    handler: F,
) -> Result<Arc<LocalValueServer>, RpcError>
where
    F: Fn(u8) -> Result<i8, i32> + Send + Sync + 'static,
{
    install_scalar_server(
        registry,
        state,
        clsid,
        iid,
        proxy_clsid,
        config,
        ScalarContract::BytePair,
        move |slot| {
            if slot != 3 && slot != 4 {
                return Err(E_FAIL);
            }
            handler(slot as u8).map(|value| u32::from(value as u8))
        },
    )
}

fn install_scalar_server<F>(
    registry: &mut ImportRegistry,
    state: &Arc<ServicesState>,
    clsid: [u8; 16],
    iid: [u8; 16],
    proxy_clsid: [u8; 16],
    config: RpcTransportConfig,
    contract: ScalarContract,
    handler: F,
) -> Result<Arc<LocalValueServer>, RpcError>
where
    F: Fn(u32) -> Result<u32, i32> + Send + Sync + 'static,
{
    if clsid == [0; 16]
        || iid == [0; 16]
        || proxy_clsid == [0; 16]
        || iid == IID_UNKNOWN
        || iid == IID_FACTORY
    {
        return Err(RpcError::InvalidConfig(
            "class and interface must be authored identifiers",
        ));
    }
    if state
        .com()
        .proxy_stub_clsid(&iid)
        .is_some_and(|existing| existing != proxy_clsid)
    {
        return Err(RpcError::InvalidConfig(
            "interface has a different proxy/stub registration",
        ));
    }
    if state
        .com_providers
        .lock()
        .expect("COM providers")
        .contains_key(&clsid)
    {
        return Err(RpcError::InvalidConfig("class is already registered"));
    }
    let prefix = clsid.iter().map(|b| format!("{b:02x}")).collect::<String>();
    if registry.has_binding(MODULE, &format!("{prefix}_QueryInterface")) {
        return Err(RpcError::InvalidConfig(
            "local proxy methods are already registered",
        ));
    }
    let objects = Arc::new(Mutex::new(ServerObjects::default()));
    let objects_for_handler = Arc::clone(&objects);
    let (client, server) = local_pair(config, move |bytes, _| {
        handle_request(bytes, &objects_for_handler, &handler)
    })?;
    let provider = Arc::new(LocalValueServer {
        state: Arc::clone(state),
        iid,
        proxy_clsid,
        contract,
        client,
        server: Mutex::new(server),
        server_objects: objects,
        proxies: Mutex::new(Proxies::default()),
    });
    let symbols = [
        "QueryInterface",
        "AddRef",
        "Release",
        "CreateInstance",
        "LockServer",
        "Invoke",
        "ByteSlot3",
        "ByteSlot4",
    ];
    let names: Vec<_> = symbols.iter().map(|s| format!("{prefix}_{s}")).collect();
    for (index, name) in names.iter().enumerate() {
        let provider = Arc::clone(&provider);
        registry.register_with_status(
            MODULE,
            name,
            ServiceStatus::Partial,
            move |args, cpu, memory| {
                let result = match index {
                    0 => {
                        if args.r8 == 0 {
                            E_POINTER as u32 as u64
                        } else {
                            memory.check_write(args.r8, 8).map_err(fault)?;
                            memory.write_u64(args.r8, 0).map_err(fault)?;
                            let mut iid = [0; 16];
                            memory.read_bytes(args.rdx, &mut iid).map_err(fault)?;
                            let (kind, _) = match provider.checked(memory, cpu.gs_base, args.rcx) {
                                Ok(proxy) => proxy,
                                Err(hr) => return Ok(hr as u32 as u64),
                            };
                            if iid != IID_UNKNOWN
                                && !(kind == Kind::Factory && iid == IID_FACTORY)
                                && !(kind == Kind::Value && iid == provider.iid)
                            {
                                E_NOINTERFACE as u32 as u64
                            } else {
                                let mut proxies =
                                    provider.proxies.lock().expect("local COM proxies");
                                let proxy =
                                    proxies.objects.get_mut(&args.rcx).expect("checked proxy");
                                let Some(refs) = proxy.references.checked_add(1) else {
                                    return Ok(E_OUTOFMEMORY as u32 as u64);
                                };
                                memory.write_u64(args.r8, args.rcx).map_err(fault)?;
                                proxy.references = refs;
                                0
                            }
                        }
                    }
                    1 | 2 => {
                        if provider.checked(memory, cpu.gs_base, args.rcx).is_err() {
                            return Err(ExitReason::IllegalInstruction(0xfe));
                        }
                        let mut proxies = provider.proxies.lock().expect("local COM proxies");
                        let proxy = proxies.objects.get_mut(&args.rcx).expect("checked proxy");
                        if index == 1 {
                            proxy.references = proxy
                                .references
                                .checked_add(1)
                                .ok_or(ExitReason::IllegalInstruction(0xfe))?;
                            u64::from(proxy.references)
                        } else {
                            let remaining = proxy
                                .references
                                .checked_sub(1)
                                .ok_or(ExitReason::IllegalInstruction(0xfe))?;
                            if remaining == 0 {
                                let remote = proxy.remote;
                                if remote != 0 {
                                    let _ =
                                        provider.call(&[WireValue::U32(3), WireValue::U64(remote)]);
                                }
                                let heap = proxies.heap.expect("proxy heap");
                                if !memory.release_heap_allocation(heap, args.rcx) {
                                    return Err(ExitReason::IllegalInstruction(0xfe));
                                }
                                proxies.objects.remove(&args.rcx);
                            } else {
                                proxy.references = remaining;
                            }
                            u64::from(remaining)
                        }
                    }
                    3 => {
                        if args.r9 == 0 {
                            E_POINTER as u32 as u64
                        } else {
                            memory.check_write(args.r9, 8).map_err(fault)?;
                            memory.write_u64(args.r9, 0).map_err(fault)?;
                            let (kind, _) = match provider.checked(memory, cpu.gs_base, args.rcx) {
                                Ok(proxy) => proxy,
                                Err(hr) => return Ok(hr as u32 as u64),
                            };
                            if kind != Kind::Factory {
                                E_NOINTERFACE as u32 as u64
                            } else if args.rdx != 0 {
                                CLASS_E_NOAGGREGATION as u32 as u64
                            } else {
                                let mut iid = [0; 16];
                                memory.read_bytes(args.r8, &mut iid).map_err(fault)?;
                                if iid != IID_UNKNOWN && iid != provider.iid {
                                    E_NOINTERFACE as u32 as u64
                                } else {
                                    let apartment = provider
                                        .identity(memory, cpu.gs_base)
                                        .expect("checked apartment");
                                    match provider.create_value(memory, apartment) {
                                        Ok(pointer) => {
                                            memory.write_u64(args.r9, pointer).map_err(fault)?;
                                            0
                                        }
                                        Err(hr) => hr as u32 as u64,
                                    }
                                }
                            }
                        }
                    }
                    4 => {
                        let (kind, _) = match provider.checked(memory, cpu.gs_base, args.rcx) {
                            Ok(proxy) => proxy,
                            Err(hr) => return Ok(hr as u32 as u64),
                        };
                        if kind != Kind::Factory {
                            E_NOINTERFACE as u32 as u64
                        } else {
                            let mut proxies = provider.proxies.lock().expect("local COM proxies");
                            let next = if args.rdx == 0 {
                                proxies.locks.checked_sub(1)
                            } else {
                                proxies.locks.checked_add(1)
                            };
                            match next {
                                Some(n) => {
                                    proxies.locks = n;
                                    0
                                }
                                None => E_FAIL as u32 as u64,
                            }
                        }
                    }
                    5 => {
                        if provider.contract != ScalarContract::Value {
                            return Ok(E_NOINTERFACE as u32 as u64);
                        }
                        if args.r8 == 0 {
                            E_POINTER as u32 as u64
                        } else {
                            memory.check_write(args.r8, 4).map_err(fault)?;
                            let (kind, remote) =
                                match provider.checked(memory, cpu.gs_base, args.rcx) {
                                    Ok(proxy) => proxy,
                                    Err(hr) => return Ok(hr as u32 as u64),
                                };
                            if kind != Kind::Value {
                                E_NOINTERFACE as u32 as u64
                            } else {
                                match provider.call(&[
                                    WireValue::U32(4),
                                    WireValue::U64(remote),
                                    WireValue::U32(args.rdx as u32),
                                ]) {
                                    Ok(values) => match values.as_slice() {
                                        [WireValue::U32(output)] => {
                                            memory.write_u32(args.r8, *output).map_err(fault)?;
                                            0
                                        }
                                        _ => E_FAIL as u32 as u64,
                                    },
                                    Err(hr) => hr as u32 as u64,
                                }
                            }
                        }
                    }
                    6 | 7 => {
                        if provider.contract != ScalarContract::BytePair {
                            return Ok(E_NOINTERFACE as u32 as u64);
                        }
                        if args.rdx == 0 {
                            return Ok(E_POINTER as u32 as u64);
                        }
                        memory.check_write(args.rdx, 1).map_err(fault)?;
                        let (kind, remote) = match provider.checked(memory, cpu.gs_base, args.rcx) {
                            Ok(proxy) => proxy,
                            Err(hr) => return Ok(hr as u32 as u64),
                        };
                        if kind != Kind::Value {
                            return Ok(E_NOINTERFACE as u32 as u64);
                        }
                        match provider.call(&[
                            WireValue::U32(4),
                            WireValue::U64(remote),
                            WireValue::U32((index - 3) as u32),
                        ]) {
                            Ok(values) => match values.as_slice() {
                                [WireValue::U32(output)] if *output <= 255 => {
                                    memory
                                        .write_bytes(args.rdx, &[*output as u8])
                                        .map_err(fault)?;
                                    0
                                }
                                _ => E_FAIL as u32 as u64,
                            },
                            Err(hr) => hr as u32 as u64,
                        }
                    }
                    _ => unreachable!(),
                };
                Ok(result)
            },
        );
    }
    let trampolines = registry.dynamic_trampolines();
    let mut methods = [0; 8];
    for (i, name) in names.iter().enumerate() {
        methods[i] = trampolines.expose(
            registry
                .service_index(MODULE, name)
                .expect("local COM method"),
        );
    }
    provider.proxies.lock().expect("local COM proxies").methods = Some(methods);
    if !state.install_com_provider(clsid, 4, provider.clone()) {
        provider.disconnect();
        return Err(RpcError::InvalidConfig(
            "class registration already exists or is full",
        ));
    }
    if !state.com().register_proxy_stub_clsid(iid, proxy_clsid) {
        state.revoke_com_provider(clsid);
        provider.disconnect();
        return Err(RpcError::InvalidConfig("proxy/stub registry is full"));
    }
    Ok(provider)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{CpuState, Register};
    use crate::dbt::DbtEngine;
    use crate::memory::MemoryPermissions;
    use crate::runtime::ServiceContext;
    use crate::services::{MockClock, register_standard_services};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CLSID: [u8; 16] = [0x91; 16];
    const IID: [u8; 16] = [0x92; 16];
    const PROXY_CLSID: [u8; 16] = [0x93; 16];
    const TEB: u64 = 0x30000;

    fn setup<F>(
        handler: F,
    ) -> (
        Arc<ServicesState>,
        ImportRegistry,
        GuestMemory,
        Arc<LocalValueServer>,
    )
    where
        F: Fn(u32) -> Result<u32, i32> + Send + Sync + 'static,
    {
        setup_with_config(RpcTransportConfig::default(), handler)
    }

    fn setup_with_config<F>(
        config: RpcTransportConfig,
        handler: F,
    ) -> (
        Arc<ServicesState>,
        ImportRegistry,
        GuestMemory,
        Arc<LocalValueServer>,
    )
    where
        F: Fn(u32) -> Result<u32, i32> + Send + Sync + 'static,
    {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let server = install_value_server(
            &mut registry,
            &state,
            CLSID,
            IID,
            PROXY_CLSID,
            config,
            handler,
        )
        .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10000, &CLSID).unwrap();
        memory.write_bytes(0x10020, &IID).unwrap();
        memory.write_bytes(0x10040, &IID_FACTORY).unwrap();
        memory.write_bytes(0x10060, &IID_UNKNOWN).unwrap();
        let mut context = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert_eq!(
            super::super::com::co_initialize_ex(&mut context, 0, 0),
            Ok(0)
        );
        (state, registry, memory, server)
    }

    fn method(
        registry: &ImportRegistry,
        memory: &mut GuestMemory,
        pointer: u64,
        slot: u64,
        args: [u64; 4],
    ) -> u64 {
        let table = memory.read_u64(pointer).unwrap();
        let entry = memory.read_u64(table + slot * 8).unwrap();
        assert!(registry.is_service_trampoline(entry));
        let mut cpu = CpuState::new(entry, 0x11f00);
        cpu.gs_base = TEB;
        for (reg, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(reg, value);
        }
        memory.write_u64(0x11f00, 0x1234).unwrap();
        registry.dispatch(entry, &mut cpu, memory).unwrap();
        assert_eq!(cpu.rip, 0x1234);
        cpu.get(Register::Rax)
    }

    fn activate(
        state: &Arc<ServicesState>,
        memory: &mut GuestMemory,
        iid: u64,
        output: u64,
    ) -> i32 {
        let mut context = ServiceContext {
            state,
            teb: TEB,
            memory,
        };
        super::super::com::co_create_instance(&mut context, 0x10000, 0, 4, iid, output).unwrap()
    }

    fn factory(state: &Arc<ServicesState>, memory: &mut GuestMemory, output: u64) -> i32 {
        let mut context = ServiceContext {
            state,
            teb: TEB,
            memory,
        };
        super::super::com::co_get_class_object(&mut context, 0x10000, 4, 0, 0x10040, output)
            .unwrap()
    }

    #[test]
    fn activation_factory_identity_method_and_release_use_guest_vtables() {
        let calls = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::clone(&calls);
        let (state, registry, mut memory, server) = setup(move |input| {
            recorded.fetch_add(1, Ordering::SeqCst);
            Ok(input + 21)
        });
        assert_eq!(activate(&state, &mut memory, 0x10020, 0x10100), 0);
        let object = memory.read_u64(0x10100).unwrap();
        assert_ne!(object, 0);
        assert_eq!(server.live_proxies(), 1);
        assert_eq!(server.live_remote_objects(), 1);
        assert_eq!(
            method(&registry, &mut memory, object, 3, [object, 21, 0x10120, 0]),
            0
        );
        assert_eq!(memory.read_u32(0x10120), Ok(42));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            method(
                &registry,
                &mut memory,
                object,
                0,
                [object, 0x10060, 0x10128, 0]
            ),
            0
        );
        assert_eq!(memory.read_u64(0x10128), Ok(object));
        assert_eq!(
            method(&registry, &mut memory, object, 1, [object, 0, 0, 0]),
            3
        );
        assert_eq!(
            method(&registry, &mut memory, object, 2, [object, 0, 0, 0]),
            2
        );
        assert_eq!(
            method(&registry, &mut memory, object, 2, [object, 0, 0, 0]),
            1
        );
        assert_eq!(
            method(&registry, &mut memory, object, 2, [object, 0, 0, 0]),
            0
        );
        assert_eq!(server.live_proxies(), 0);
        assert_eq!(server.live_remote_objects(), 0);

        assert_eq!(factory(&state, &mut memory, 0x10140), 0);
        let factory = memory.read_u64(0x10140).unwrap();
        assert_eq!(
            method(
                &registry,
                &mut memory,
                factory,
                3,
                [factory, 0, 0x10020, 0x10148]
            ),
            0
        );
        let created = memory.read_u64(0x10148).unwrap();
        assert_eq!(
            method(&registry, &mut memory, created, 3, [created, 1, 0x10150, 0]),
            0
        );
        assert_eq!(memory.read_u32(0x10150), Ok(22));
        assert_eq!(
            method(&registry, &mut memory, created, 2, [created, 0, 0, 0]),
            0
        );
        assert_eq!(
            method(&registry, &mut memory, factory, 2, [factory, 0, 0, 0]),
            0
        );
        assert_eq!(server.live_proxies(), 0);
        assert_eq!(server.live_remote_objects(), 0);
    }

    #[test]
    fn phoenix_xxxiv_byte_pair_guest_vtable_and_lifetime() {
        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut registry = ImportRegistry::new();
        register_standard_services(&mut registry, Arc::clone(&state));
        let server = install_byte_pair_server(
            &mut registry,
            &state,
            CLSID,
            IID,
            PROXY_CLSID,
            RpcTransportConfig::default(),
            |slot| match slot {
                3 => Ok(-127),
                4 => Ok(66),
                _ => Err(E_FAIL),
            },
        )
        .unwrap();
        let mut memory = GuestMemory::new();
        memory
            .map_region(0x10000, 0x2000, MemoryPermissions::READ_WRITE)
            .unwrap();
        memory.write_bytes(0x10000, &CLSID).unwrap();
        memory.write_bytes(0x10020, &IID).unwrap();
        memory.write_bytes(0x10060, &IID_UNKNOWN).unwrap();
        let mut context = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert_eq!(
            super::super::com::co_initialize_ex(&mut context, 0, 0),
            Ok(0)
        );
        assert_eq!(
            super::super::com::co_create_instance(&mut context, 0x10000, 0, 5, 0x10020, 0x10100),
            Ok(0)
        );
        let object = memory.read_u64(0x10100).unwrap();
        memory
            .write_bytes(0x10120, &[0xaa, 0xbb, 0xcc, 0xdd])
            .unwrap();
        assert_eq!(
            method(&registry, &mut memory, object, 3, [object, 0x10121, 0, 0]),
            0
        );
        assert_eq!(
            method(&registry, &mut memory, object, 4, [object, 0x10122, 0, 0]),
            0
        );
        let mut actual = [0; 4];
        memory.read_bytes(0x10120, &mut actual).unwrap();
        assert_eq!(actual, [0xaa, 0x81, 0x42, 0xdd]);
        assert_eq!(
            method(&registry, &mut memory, object, 3, [object, 0, 0, 0]),
            E_POINTER as u32 as u64
        );
        assert_eq!(
            method(
                &registry,
                &mut memory,
                object,
                0,
                [object, 0x10060, 0x10128, 0]
            ),
            0
        );
        assert_eq!(memory.read_u64(0x10128), Ok(object));
        assert_eq!(
            method(&registry, &mut memory, object, 2, [object, 0, 0, 0]),
            1
        );
        assert_eq!(
            method(&registry, &mut memory, object, 2, [object, 0, 0, 0]),
            0
        );
        assert_eq!(server.live_proxies(), 0);
        assert_eq!(server.live_remote_objects(), 0);
    }

    #[test]
    fn combined_inproc_and_local_context_selects_admitted_local_provider() {
        let (state, registry, mut memory, server) = setup(|input| Ok(input));
        let mut context = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert_eq!(
            super::super::com::co_create_instance(&mut context, 0x10000, 0, 1, 0x10020, 0x10100,),
            Ok(super::super::com::REGDB_E_CLASSNOTREG)
        );
        assert_eq!(server.live_remote_objects(), 0);
        assert_eq!(
            super::super::com::co_create_instance(&mut context, 0x10000, 0, 5, 0x10020, 0x10100,),
            Ok(0)
        );
        let object = memory.read_u64(0x10100).unwrap();
        assert_ne!(object, 0);
        assert_eq!(
            method(&registry, &mut memory, object, 2, [object, 0, 0, 0]),
            0
        );
        assert_eq!(server.live_remote_objects(), 0);
    }

    #[test]
    fn bad_output_is_rejected_before_remote_activation() {
        let (state, _, mut memory, server) = setup(|_| Ok(1));
        let mut context = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert!(matches!(
            super::super::com::co_create_instance(&mut context, 0x10000, 0, 4, 0x10020, 0x90000,),
            Err(ExitReason::MemoryFault(_))
        ));
        assert_eq!(server.live_remote_objects(), 0);
        assert_eq!(server.live_proxies(), 0);
    }

    #[test]
    fn final_mta_uninitialize_retires_proxy_and_remote_object() {
        let (state, _, mut memory, server) = setup(|_| Ok(1));
        let mut other = ServiceContext {
            state: &state,
            teb: TEB + 1,
            memory: &mut memory,
        };
        assert_eq!(super::super::com::co_initialize_ex(&mut other, 0, 0), Ok(0));
        assert_eq!(activate(&state, &mut memory, 0x10020, 0x10100), 0);
        let object = memory.read_u64(0x10100).unwrap();
        let mut first = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert_eq!(super::super::com::co_uninitialize(&mut first), Ok(()));
        assert_eq!(server.live_proxies(), 1);
        let mut last = ServiceContext {
            state: &state,
            teb: TEB + 1,
            memory: &mut memory,
        };
        assert_eq!(super::super::com::co_uninitialize(&mut last), Ok(()));
        assert_eq!(server.live_proxies(), 0);
        assert_eq!(server.live_remote_objects(), 0);
        assert!(memory.read_u64(object).is_err());
    }

    #[test]
    fn repeated_initialize_keeps_proxy_until_matching_final_uninitialize() {
        let (state, _, mut memory, server) = setup(|_| Ok(1));
        let mut context = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert_eq!(
            super::super::com::co_initialize_ex(&mut context, 0, 0),
            Ok(1)
        );
        assert_eq!(activate(&state, &mut memory, 0x10020, 0x10100), 0);
        let mut context = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert_eq!(super::super::com::co_uninitialize(&mut context), Ok(()));
        assert_eq!(server.live_proxies(), 1);
        assert_eq!(server.live_remote_objects(), 1);
        assert_eq!(super::super::com::co_uninitialize(&mut context), Ok(()));
        assert_eq!(server.live_proxies(), 0);
        assert_eq!(server.live_remote_objects(), 0);
    }

    #[test]
    fn final_mta_usage_cookie_retires_implicit_apartment_proxy() {
        let (state, _, mut memory, server) = setup(|_| Ok(1));
        let mut context = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert_eq!(super::super::com::co_uninitialize(&mut context), Ok(()));
        assert_eq!(
            super::super::com_ext::co_increment_mta_usage(&mut context, 0x10180),
            Ok(0)
        );
        let cookie = memory.read_u64(0x10180).unwrap();
        assert_ne!(cookie, 0);
        assert_eq!(activate(&state, &mut memory, 0x10020, 0x10100), 0);
        assert_eq!(server.live_remote_objects(), 1);
        let mut context = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert_eq!(
            super::super::com_ext::co_decrement_mta_usage(&mut context, cookie),
            Ok(0)
        );
        assert_eq!(server.live_proxies(), 0);
        assert_eq!(server.live_remote_objects(), 0);
    }

    #[test]
    fn failed_activation_and_disconnect_do_not_publish_success() {
        let (state, registry, mut memory, server) = setup(|_| Ok(5));
        memory.write_bytes(0x10020, &[0x55; 16]).unwrap();
        assert_eq!(
            activate(&state, &mut memory, 0x10020, 0x10100),
            E_NOINTERFACE
        );
        assert_eq!(memory.read_u64(0x10100), Ok(0));
        assert_eq!(server.live_proxies(), 0);
        assert_eq!(server.live_remote_objects(), 0);
        memory.write_bytes(0x10020, &IID).unwrap();
        assert_eq!(activate(&state, &mut memory, 0x10020, 0x10100), 0);
        let object = memory.read_u64(0x10100).unwrap();
        server.disconnect();
        assert_eq!(server.live_remote_objects(), 0);
        assert_eq!(
            method(&registry, &mut memory, object, 3, [object, 1, 0x10120, 0]),
            RPC_E_DISCONNECTED as u32 as u64
        );
        assert_eq!(memory.read_u32(0x10120), Ok(0));
        assert_eq!(
            method(&registry, &mut memory, object, 2, [object, 0, 0, 0]),
            0
        );
        assert_eq!(server.live_proxies(), 0);
    }

    #[test]
    fn proxy_registry_and_apartment_gate_new_activation_and_calls() {
        let (state, registry, mut memory, server) = setup(|_| Ok(9));
        assert_eq!(state.com().proxy_stub_clsid(&IID), Some(PROXY_CLSID));
        assert_eq!(activate(&state, &mut memory, 0x10020, 0x10100), 0);
        let object = memory.read_u64(0x10100).unwrap();
        let mut other = ServiceContext {
            state: &state,
            teb: TEB + 1,
            memory: &mut memory,
        };
        assert_eq!(super::super::com::co_initialize_ex(&mut other, 0, 2), Ok(0));
        assert!(matches!(
            server.checked(&mut memory, TEB + 1, object),
            Err(RPC_E_WRONG_THREAD)
        ));
        assert!(state.com().register_proxy_stub_clsid(IID, [0x94; 16]));
        assert_eq!(
            activate(&state, &mut memory, 0x10020, 0x10140),
            E_NOINTERFACE
        );
        assert_eq!(memory.read_u64(0x10140), Ok(0));
        assert_eq!(server.live_proxies(), 1);
        assert_eq!(
            method(&registry, &mut memory, object, 2, [object, 0, 0, 0]),
            0
        );
    }

    #[test]
    fn server_method_hresult_is_preserved_without_output_mutation() {
        const E_ACCESSDENIED: i32 = 0x8007_0005u32 as i32;
        let (state, registry, mut memory, server) = setup(|_| Err(E_ACCESSDENIED));
        assert_eq!(activate(&state, &mut memory, 0x10020, 0x10100), 0);
        let object = memory.read_u64(0x10100).unwrap();
        memory.write_u32(0x10120, 0xdead_beef).unwrap();
        assert_eq!(
            method(&registry, &mut memory, object, 3, [object, 7, 0x10120, 0]),
            E_ACCESSDENIED as u32 as u64
        );
        assert_eq!(memory.read_u32(0x10120), Ok(0xdead_beef));
        assert_eq!(server.live_proxies(), 1);
        assert_eq!(
            method(&registry, &mut memory, object, 2, [object, 0, 0, 0]),
            0
        );
    }

    #[test]
    fn multi_interface_activation_shares_iunknown_identity_and_references() {
        let (state, registry, mut memory, server) = setup(|_| Ok(1));
        memory.write_u64(0x10200, 0x10020).unwrap();
        memory.write_u64(0x10218, 0x10060).unwrap();
        let mut context = ServiceContext {
            state: &state,
            teb: TEB,
            memory: &mut memory,
        };
        assert_eq!(
            super::super::com::co_create_instance_ex(&mut context, 0x10000, 0, 4, 0, 2, 0x10200),
            Ok(0)
        );
        let first = memory.read_u64(0x10208).unwrap();
        assert_ne!(first, 0);
        assert_eq!(memory.read_u64(0x10220), Ok(first));
        assert_eq!(memory.read_u32(0x10210), Ok(0));
        assert_eq!(memory.read_u32(0x10228), Ok(0));
        assert_eq!(
            method(&registry, &mut memory, first, 2, [first, 0, 0, 0]),
            1
        );
        assert_eq!(
            method(&registry, &mut memory, first, 2, [first, 0, 0, 0]),
            0
        );
        assert_eq!(server.live_proxies(), 0);
    }

    #[test]
    fn authored_guest_calls_proxy_method_through_win64_vtable() {
        let (state, registry, mut memory, server) = setup(|input| Ok(input + 7));
        assert_eq!(activate(&state, &mut memory, 0x10020, 0x10100), 0);
        let object = memory.read_u64(0x10100).unwrap();
        // Original x86-64 fixture: load the guest object's fourth vtable
        // entry, invoke it with the Win64 register and shadow-space ABI,
        // then halt. The service dispatch is reached by actual guest code.
        let mut code = vec![0x48, 0xb9]; // mov rcx, object
        code.extend_from_slice(&object.to_le_bytes());
        code.extend_from_slice(&[0x48, 0x8b, 0x01, 0x48, 0x8b, 0x40, 0x18]);
        code.extend_from_slice(&[0xba, 35, 0, 0, 0]); // mov edx, 35
        code.extend_from_slice(&[0x49, 0xb8]); // mov r8, output
        code.extend_from_slice(&0x10120u64.to_le_bytes());
        code.extend_from_slice(&[
            0x48, 0x83, 0xec, 0x28, 0xff, 0xd0, 0x48, 0x83, 0xc4, 0x28, 0xf4,
        ]);
        memory
            .map_region_with_data(0x20000, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        let mut engine = DbtEngine::new(256 * 1024).unwrap();
        engine.set_import_registry(registry);
        let mut cpu = CpuState::new(0x20000, 0x11e00);
        cpu.gs_base = TEB;
        let execution = engine.run(&mut cpu, &mut memory, 1000);
        assert_eq!(execution.exit_reason, ExitReason::Halt);
        assert_eq!(cpu.get(Register::Rax), 0);
        assert_eq!(memory.read_u32(0x10120), Ok(42));
        assert_eq!(server.live_proxies(), 1);
    }

    #[test]
    fn method_timeout_is_bounded_and_preserves_guest_output() {
        let config = RpcTransportConfig {
            default_timeout: std::time::Duration::from_millis(10),
            ..RpcTransportConfig::default()
        };
        let (state, registry, mut memory, server) = setup_with_config(config, |_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            Ok(99)
        });
        assert_eq!(activate(&state, &mut memory, 0x10020, 0x10100), 0);
        let object = memory.read_u64(0x10100).unwrap();
        memory.write_u32(0x10120, 0x1234_5678).unwrap();
        assert_eq!(
            method(&registry, &mut memory, object, 3, [object, 1, 0x10120, 0]),
            RPC_E_TIMEOUT as u32 as u64
        );
        assert_eq!(memory.read_u32(0x10120), Ok(0x1234_5678));
        assert_eq!(server.live_proxies(), 1);
    }
}
