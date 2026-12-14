/// One consumer owns every provisioned module its observed import traverses.
/// Forwarder graph edges describe initialization order, but a new importer of
/// a resident forwarder must itself retain the terminal target of its IAT.
fn import_dependency_edges(graph: &ModuleGraph) -> BTreeSet<(usize, usize)> {
    let names: BTreeMap<_, _> = graph
        .modules()
        .iter()
        .enumerate()
        .map(|(index, node)| (node.canonical_file_name.as_str(), index))
        .collect();
    let mut edges = BTreeSet::new();
    for resolution in graph.import_resolutions() {
        let consumer = resolution.consumer.index;
        if let Some(&provider) = names.get(resolution.normalized_module.as_str())
            && graph
                .dependency_edges()
                .contains(&crate::module_graph::DependencyEdge { consumer, provider })
        {
            edges.insert((consumer, provider));
        }
        for step in &resolution.forwarder_chain {
            edges.insert((consumer, step.provider.index));
            if let Some(&provider) = names.get(step.target_module.as_str()) {
                edges.insert((consumer, provider));
            }
        }
        if let crate::module_graph::ImportOutcome::Resolved { provider, .. } = &resolution.outcome {
            edges.insert((consumer, provider.index));
        }
    }
    edges
}

/// Prepare the fresh members of a provisioned dependency closure as one
/// transaction. Resident providers keep their established image bases and
/// existing import slots, TLS and initialization state.
pub(crate) fn prepare_runtime_module_load(
    store: &ProvisionedModuleStore,
    root: &str,
    services: &RuntimeServiceKeys,
    catalog: &crate::services::modules::Modules,
    thread_tls_base: u64,
    other_tls_bases: &[u64],
    memory: &mut GuestMemory,
) -> Result<RuntimeLoadPreparation, RuntimeLoadError> {
    let all_modules: Vec<_> = store.modules().collect();
    let all_package: Vec<PackageModule<'_>> = all_modules
        .iter()
        .map(|module| PackageModule {
            file_name: module.name(),
            bytes: module.bytes(),
        })
        .collect();
    let all_graph = ModuleGraph::build(&all_package).map_err(RuntimeLoadError::Graph)?;

    let canonical = root.to_ascii_lowercase();
    let root_index = store
        .get(&canonical)
        .and_then(|module| {
            all_graph
                .modules()
                .iter()
                .position(|node| node.canonical_file_name == module.canonical_name())
        })
        .ok_or_else(|| RuntimeLoadError::UnknownModule {
            name: root.to_owned(),
        })?;
    let all_edges = import_dependency_edges(&all_graph);
    let mut selected = BTreeSet::from([root_index]);
    let mut queue = VecDeque::from([root_index]);
    while let Some(consumer) = queue.pop_front() {
        for &(_, provider) in all_edges.iter().filter(|(source, _)| *source == consumer) {
            if selected.insert(provider) {
                queue.push_back(provider);
            }
        }
    }

    // Admission and execution may use different registry instances.
    // Every module must retain exactly one authoritative owner.
    for &index in &selected {
        let module = all_modules[index];

        if services.owns_module(module.canonical_name())
            && !store.is_runtime_image(module.canonical_name())
        {
            return Err(RuntimeLoadError::Registration {
                detail: format!(
                    "module identity {:?} belongs to the active service registry",
                    module.canonical_name()
                ),
            });
        }
    }

    let selected_package: Vec<PackageModule<'_>> = selected
        .iter()
        .map(|&index| PackageModule {
            file_name: all_modules[index].name(),
            bytes: all_modules[index].bytes(),
        })
        .collect();
    let graph = ModuleGraph::build(&selected_package).map_err(RuntimeLoadError::Graph)?;
    let image_names: BTreeSet<_> = graph
        .modules()
        .iter()
        .map(|module| module.canonical_file_name.as_str())
        .collect();
    let cyclic_batch = graph
        .dependency_order()
        .iter()
        .any(|component| matches!(component, DependencyComponent::Circular(_)));

    let parsed: Vec<ParsedPe> = selected_package
        .iter()
        .map(|module| ParsedPe::parse(module.bytes))
        .collect::<Result<_, _>>()
        .map_err(RuntimeLoadError::Pe)?;
    let images: Vec<ExplicitModuleImage<'_>> = parsed
        .iter()
        .zip(selected_package.iter())
        .map(|(pe, module)| ExplicitModuleImage {
            pe,
            bytes: module.bytes,
        })
        .collect();
    let resident_bases: Vec<_> = graph
        .modules()
        .iter()
        .map(|node| catalog.handle_for_normalized(&node.canonical_file_name))
        .collect();
    for (index, base) in resident_bases.iter().enumerate() {
        if let Some(base) = base {
            if cyclic_batch || catalog.is_cycle_batch_member(*base) {
                return Err(RuntimeLoadError::SharedCycle {
                    name: graph.modules()[index].file_name.clone(),
                });
            }
            if !catalog.can_acquire_dynamic_reference(*base) {
                return Err(RuntimeLoadError::TransitioningProvider {
                    name: graph.modules()[index].file_name.clone(),
                });
            }
        }
    }
    let fresh: BTreeSet<_> = resident_bases
        .iter()
        .enumerate()
        .filter_map(|(index, base)| base.is_none().then_some(index))
        .collect();
    let fresh_images: Vec<_> = fresh.iter().map(|&index| images[index]).collect();
    let descriptors: Vec<ModuleImageDescriptor> = fresh
        .iter()
        .map(|&index| ModuleImageDescriptor::from_parsed_pe(&parsed[index]))
        .collect();
    let occupied: Vec<AddressInterval> = memory
        .occupied_intervals()
        .into_iter()
        .map(|(start, end)| AddressInterval::new(start, end))
        .collect();
    let plan = ModuleLayoutPlan::build(RUNTIME_MODULE_ARENA, &occupied, &descriptors)
        .map_err(RuntimeLoadError::Layout)?;
    for image in plan.images() {
        if let ImageLayoutOutcome::Failed(reason) = image.outcome {
            return Err(RuntimeLoadError::ImageNotPlaced {
                image_index: image.index,
                reason,
            });
        }
    }
    let fresh_bases = plan
        .base_addresses()
        .ok_or(RuntimeLoadError::ArithmeticOverflow)?;
    let mut planned = fresh_bases.iter().copied();
    let bases: Vec<_> = resident_bases
        .iter()
        .map(|base| {
            base.unwrap_or_else(|| {
                planned
                    .next()
                    .expect("one planned base for each fresh image")
            })
        })
        .collect();
    let root_position = graph
        .modules()
        .iter()
        .position(|node| node.canonical_file_name == canonical)
        .expect("root is in the selected graph");
    let mut incoming: BTreeMap<u64, usize> = BTreeMap::from([(bases[root_position], 1)]);
    let mut dependencies = BTreeMap::<u64, Vec<u64>>::new();
    let mut resident_refs = Vec::new();
    if cyclic_batch {
        // Preserve the bounded fresh-only cyclic batch contract. The root
        // owns one reference per other member; cyclic edges themselves must
        // never be counted as independent owners.
        let members = bases
            .iter()
            .copied()
            .filter(|base| *base != bases[root_position])
            .collect();
        dependencies.insert(bases[root_position], members);
    } else {
        for (consumer, provider_index) in import_dependency_edges(&graph) {
            if fresh.contains(&consumer) {
                let provider = bases[provider_index];
                dependencies
                    .entry(bases[consumer])
                    .or_default()
                    .push(provider);
                if fresh.contains(&provider_index) {
                    *incoming.entry(provider).or_default() += 1;
                } else {
                    resident_refs.push(provider);
                }
            }
        }
    }
    if !catalog.can_add_resident_references(&resident_refs) {
        return Err(RuntimeLoadError::Registration {
            detail: "resident dependency reference limit".into(),
        });
    }
    let additional_refs: Vec<_> = incoming
        .into_iter()
        .flat_map(|(base, count)| std::iter::repeat_n(base, count - 1))
        .collect();
    let binding_plan =
        ModuleBindingPlan::build(&graph, &bases).map_err(RuntimeLoadError::BindingPlan)?;

    // Resolve every import before mutation. Service fallback applies exactly
    // to slots the graph could not resolve inside the package; structural
    // outcomes the planner rejected — overlapping slots, arithmetic overflow
    // — refuse the load before mutation rather than being overwritten.
    // Candidates mirror the startup path: the terminal forwarder target
    // first, then the graph-normalized module spelling.
    let mut service_slots = Vec::new();
    let mut failures = Vec::new();
    let mut failure_code = 1114;
    for resolution in binding_plan.slots() {
        if !fresh.contains(&resolution.consumer.index) {
            continue;
        }
        use crate::module_binding::{BindingOutcome, UnresolvedBindingReason};
        match &resolution.outcome {
            BindingOutcome::Resolved(_) => continue,
            BindingOutcome::Unresolved(UnresolvedBindingReason::Import(_)) => {}
            BindingOutcome::Unresolved(reason) => {
                failures.push(RuntimeLoadError::StructuralSlot {
                    module: resolution.requested_module.clone(),
                    symbol: resolution.requested_symbol.to_string(),
                    detail: format!("{reason:?}"),
                }.to_string());
                continue;
            }
        }
        let slot_address = bases[resolution.consumer.index]
            .checked_add(u64::from(resolution.slot_rva))
            .ok_or(RuntimeLoadError::ArithmeticOverflow)?;
        let (module, name) = if let Some(step) = resolution.forwarder_chain.last() {
            (
                step.target_module.clone(),
                crate::package::export_key_to_import_name(&step.target_export),
            )
        } else {
            (
                resolution.normalized_module.clone(),
                resolution.requested_symbol.clone(),
            )
        };
        // A selected image is the authoritative owner of its own exports.
        // Service fallback for a missing symbol would manufacture a hybrid
        // provider with an image handle and service-owned code.
        if image_names.contains(module.to_ascii_lowercase().as_str()) {
            failure_code = 127;
            failures.push(RuntimeLoadError::MissingImageExport {
                module,
                symbol: name.to_string(),
            }.to_string());
            continue;
        }
        let Some((index, status, data)) = services.lookup(&module, &name) else {
            failures.push(format!("consumer={} slot={:#x} requested={}!{} unresolved={:?}", resolution.consumer.file_name, resolution.slot_rva, module, name, resolution.outcome));
            continue;
        };
        if status == ServiceStatus::Stub {
            failure_code = 50;
            failures.push(RuntimeLoadError::StubService {
                module: module.clone(),
                symbol: name.to_string(),
            }.to_string());
            continue;
        }
        if data && !services.data_providers.contains_key(&index) {
            failure_code = 50;
            failures.push(RuntimeLoadError::UnsupportedDataImport {
                module: module.clone(),
                symbol: name.to_string(),
            }.to_string());
            continue;
        }
        service_slots.push((index, slot_address));
    }

    if !failures.is_empty() {
        return Err(RuntimeLoadError::BindingFailures { failures, code: failure_code });
    }

    // Validate every catalog registration before the memory transaction, so
    // a registration failure can never strand prepared memory or a partially
    // published batch. Execution is single-threaded and cooperative, so the
    // validation stays exact through the registration itself.
    let registration_metadata: Vec<_> = graph
        .modules()
        .iter()
        .enumerate()
        .filter(|(index, _)| fresh.contains(index))
        .map(
            |(index, node)| crate::services::modules::DynamicModuleRegistration {
                name: node.file_name.clone(),
                base: bases[index],
                size: parsed[index].size_of_image,
                exports: node.exports.clone(),
                // Validation-only metadata: the registration closure captures
                // the real detach initializers from the attach sequence.
                detach: None,
                batch_members: Vec::new(),
            },
        )
        .collect();
    if let Err(error) = catalog.validate_dynamic_batch(&registration_metadata) {
        return Err(RuntimeLoadError::Registration {
            detail: error.to_string(),
        });
    }

    // The one rollback snapshot for this preparation: mapping, relocation,
    // exception registration, IAT binding, TLS allocation and service data
    // providers all mutate memory and loader metadata here, and there is no
    // targeted undo for the allocation/metadata portion. Inner steps run
    // without their own snapshots and rely on this restore on error.
    let before = memory.clone();
    let prepared = (|| {
        let fresh_reservations =
            map_module_batch_without_snapshot(&fresh_images, &plan, memory)
                .map_err(RuntimeLoadError::Map)?;
        relocate_module_batch_without_snapshot(&fresh_images, &fresh_reservations, memory)
            .map_err(RuntimeLoadError::Relocate)?;
        register_module_exception_directories(&fresh_images, &fresh_reservations, memory)
            .map_err(RuntimeLoadError::Exceptions)?;
        let mut fresh_records = fresh_reservations.iter();
        let reservations: Vec<_> = parsed
            .iter()
            .enumerate()
            .map(|(index, pe)| {
                if fresh.contains(&index) {
                    let mut reservation = *fresh_records.next().expect("mapped fresh image");
                    reservation.image_index = index;
                    reservation
                } else {
                    let base = bases[index];
                    ModuleReservation {
                        image_index: index,
                        base,
                        end: base + u64::from(pe.size_of_image),
                        used_preferred_base: base == pe.image_base,
                        entry_point: (pe.entry_point_rva != 0)
                            .then_some(base + u64::from(pe.entry_point_rva)),
                    }
                }
            })
            .collect();
        let iat_report = bind_module_iat_selected(
            &images,
            &reservations,
            &graph,
            &binding_plan,
            memory,
            Some(&fresh),
        )
        .map_err(RuntimeLoadError::Bind)?;
        let fresh_tls = prepare_module_tls_across_threads(
            &fresh_images,
            &fresh_reservations,
            memory,
            thread_tls_base,
            other_tls_bases,
        )
        .map_err(RuntimeLoadError::Tls)?;
        let mut fresh_reports = fresh_tls.into_iter();
        let tls: Vec<_> = (0..images.len())
            .map(|index| {
                if fresh.contains(&index) {
                    let mut report = fresh_reports.next().expect("prepared fresh image");
                    report.image_index = index;
                    report
                } else {
                    crate::module_tls::ModuleTlsReport {
                        image_index: index,
                        prepared: None,
                    }
                }
            })
            .collect();
        let templates = crate::module_tls::static_tls_templates_with_owners(&tls, &bases);
        for report in &tls {
            if let Some(prepared) = &report.prepared {
                memory.record_runtime_tls_slot(
                    bases[report.image_index],
                    thread_tls_base,
                    prepared.tls_index,
                    prepared.storage.map(|storage| storage.base),
                );
            }
        }
        for &array in other_tls_bases {
            // All entries are runtime-owned; their allocations are tracked
            // by image and array, not by the thread's fixed-region list.
            crate::module_tls::initialize_worker_static_tls(
                memory,
                array,
                &templates,
                &mut Vec::new(),
            )
            .map_err(RuntimeLoadError::Memory)?;
        }
        for &(index, slot_address) in &service_slots {
            // Trampoline exposure is deliberately outside the memory
            // transaction: it is deterministic and idempotent per service
            // index, and the exposed trampolines are host service dispatch
            // entries the guest could already reach through any static import
            // of the same service. A rolled-back preparation therefore leaves
            // no exploitable guest-visible state behind — nothing in guest
            // memory references the trampoline.
            // Data imports point to actual writable guest cells, never code.
            // Their providers are memory-local and participate in rollback.
            let address = if let Some(provider) = services.data_providers.get(&index) {
                provider(memory).map_err(RuntimeLoadError::Memory)?
            } else {
                services.trampolines.expose(index)
            };
            memory
                .write_u64_bypass(slot_address, address)
                .map_err(RuntimeLoadError::Memory)?;
        }
        let written = iat_report.written_slot_count() + service_slots.len();
        let total = binding_plan
            .slots()
            .iter()
            .filter(|slot| fresh.contains(&slot.consumer.index))
            .count();
        if written != total {
            return Err(RuntimeLoadError::UnwrittenSlots { written, total });
        }
        // Initialization planning stays inside the rollback closure: the
        // contract is that any preparation error leaves the address space
        // unchanged.
        let init_plan = plan_module_initialization(
            &selected_package,
            &images,
            &graph,
            &reservations,
            Some(&tls),
        )
        .map_err(RuntimeLoadError::InitializationPlan)?;
        Ok((init_plan, tls))
    })();
    let (init_plan, tls) = match prepared {
        Ok(done) => {
            // Release the snapshot before building the result records.
            drop(before);
            // Register real `BinkOpen` entry RIPs at the actual mapped
            // base of each freshly placed image, not only at the
            // preferred base used at admission: the layout planner may
            // have fallen back to another base in the arena. Doing this
            // only on the `Ok` arm keeps a rolled-back load from
            // registering watches for an image that was never placed.
            for (index, node) in graph.modules().iter().enumerate() {
                if fresh.contains(&index)
                    && node
                        .canonical_file_name
                        .eq_ignore_ascii_case(crate::module_store::BINK_REAL_MODULE)
                {
                    crate::module_store::register_bink_open_watch_rips(
                        bases[index],
                        &crate::module_store::bink_open_scan(node.exports.as_ref()).1,
                    );
                    crate::module_store::register_bink_watch_rips(
                        bases[index],
                        &crate::module_store::bink_watch_rvas(
                            node.exports.as_ref(),
                            images[index].pe.entry_point_rva,
                        ),
                    );
                }
            }
            done
        }
        Err(error) => {
            *memory = before;
            return Err(error);
        }
    };

    let mut initializers = Vec::new();
    for component in &init_plan.components {
        // Circular strongly connected components initialize in package-index
        // member order, deterministic per batch. Import binding completes
        // for the whole batch before any of these initializers runs. The
        // chosen member order is a Xenora policy.
        let members: Vec<&crate::module_init::ModuleInitializationMetadata> = match component {
            ModuleInitializationComponent::Acyclic(metadata) => vec![metadata],
            ModuleInitializationComponent::Circular(members) => members.iter().collect(),
        };
        for metadata in members {
            if !fresh.contains(&metadata.image_index) {
                continue;
            }
            let base = bases[metadata.image_index];
            for &callback in &metadata.tls_callbacks {
                initializers.push(InitializerCall {
                    entry: callback,
                    args: [base, 1, 0, 0],
                    dll_main: false,
                });
            }
            if let ModuleInitializationEntry::DllMain { address } = metadata.entry {
                initializers.push(InitializerCall {
                    entry: address,
                    args: [base, 1, 0, 0],
                    dll_main: true,
                });
            }
        }
    }

    let registrations = registration_metadata
        .into_iter()
        .map(|registration| {
            (
                registration.name,
                registration.base,
                registration.size,
                registration.exports,
            )
        })
        .collect();
    Ok(RuntimeLoadPreparation {
        root_handle: bases[root_position],
        cyclic_batch,
        registrations,
        initializers,
        tls_templates: crate::module_tls::static_tls_templates_with_owners(&tls, &bases),
        dependencies,
        additional_refs,
        resident_refs,
    })
}
