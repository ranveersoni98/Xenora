# SPDX-License-Identifier: GPL-3.0-or-later
"""Typed runtime service inventory from crates/loader/runtime/services.txt.

Separates canonical services from API-set aliases. Does not execute guests or
modify runtime crates.
"""
from __future__ import annotations

import json
import re
from collections import defaultdict
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any


SERVICES_REL = Path("crates/loader/runtime/services.txt")
STATUS_VALUES = frozenset({"implemented", "partial", "stub"})
# Keep in step with `validate_before` in crates/import-gen/src/typed.rs: the
# hook name selects an action and the argument must have the expected type.
BEFORE_HOOKS = {
    "run_pending_writer_for_fd": "i32",
    "run_pending_writer_for_stream": "ptr",
}
_HOOK_SPEC = re.compile(r"([A-Za-z_][A-Za-z0-9_]*)\(([A-Za-z_][A-Za-z0-9_]*)\)")
_REPEATABLE_FIELDS = frozenset({"alias", "test", "note"})


@dataclass
class ServiceRecord:
    library: str
    symbol: str
    signature: str
    handler: str
    status: str
    aliases: list[str] = field(default_factory=list)
    fails: str = ""
    ref: str = ""
    tests: list[str] = field(default_factory=list)
    before: str = ""
    provider: str = ""
    callback: bool = False
    module_service: bool = False

    @property
    def key(self) -> str:
        return f"{self.library}!{self.symbol}"


@dataclass
class RuntimeInventory:
    service_count: int
    by_status: dict[str, int]
    implemented: list[str]
    partial: list[str]
    stub: list[str]
    independently_verified: list[str]
    aliases: list[dict[str, str]]
    alias_count: int
    libraries: dict[str, int]
    services: list[dict[str, Any]]
    notes: list[str]

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


_SERVICE_HEAD = re.compile(
    r"^(service|callback|module_service)(\s+module_service)?\s+(\S+)\s+(\S+)\((.*)\)\s*->\s*(\S+)\s*$"
)
_DATA_HEAD = re.compile(r"^data\s+(\S+)\s+(\S+)\s*$")


def _parameter_kinds(signature: str) -> dict[str, str]:
    parameters, _, _ = signature.partition(") ->")
    kinds: dict[str, str] = {}
    for parameter in parameters.strip("()").split(","):
        name, separator, kind = parameter.strip().partition(":")
        if separator and name:
            kinds[name.strip()] = kind.strip()
    return kinds


def _validate_before(value: str, signature: str) -> None:
    match = _HOOK_SPEC.fullmatch(value)
    if not match:
        raise ValueError(f"invalid before hook {value!r}")
    hook, argument = match.groups()
    kind = _parameter_kinds(signature).get(argument)
    if kind is None:
        raise ValueError(f"invalid before hook {value!r}")
    if BEFORE_HOOKS.get(hook) != kind:
        raise ValueError(f"unknown before hook {value!r}")


def _validate_callback_parameters(params: str) -> None:
    # The typed generator's callback path carries only integer arguments,
    # pointers and handles; it has no XMM state or typed out adapters.
    if not params.strip():
        return
    names: set[str] = set()
    for parameter in params.split(","):
        name, separator, kind = parameter.partition(":")
        name, kind = name.strip(), kind.strip()
        if not separator or not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name):
            raise ValueError(f"invalid callback task parameter {parameter!r}")
        if name in names:
            raise ValueError(f"duplicate callback task parameter {name!r}")
        names.add(name)
        if kind not in {"u32", "i32", "u64", "bool32", "handle", "ptr"}:
            raise ValueError(f"a callback task does not carry {kind!r}")


def parse_services_text(text: str) -> list[ServiceRecord]:
    services: list[ServiceRecord] = []
    current: ServiceRecord | None = None
    seen_fields: set[str] = set()
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith(("service ", "callback ", "module_service ")):
            match = _SERVICE_HEAD.match(line)
            if not match:
                raise ValueError(f"bad service header: {line}")
            kind, combined_module_service, library, symbol, params, result = match.groups()
            if combined_module_service and kind != "callback":
                raise ValueError(f"bad service header: {line}")
            if kind == "callback":
                _validate_callback_parameters(params)
            current = ServiceRecord(
                library=library,
                symbol=symbol,
                signature=f"({params}) -> {result}",
                handler="",
                status="",
                callback=kind == "callback",
                module_service=kind == "module_service" or bool(combined_module_service),
            )
            services.append(current)
            seen_fields.clear()
            continue
        if line.startswith("data "):
            match = _DATA_HEAD.match(line)
            if not match:
                raise ValueError(f"bad data header: {line}")
            library, symbol = match.groups()
            current = ServiceRecord(
                library=library,
                symbol=symbol,
                signature="variable",
                handler="",
                status="",
            )
            services.append(current)
            seen_fields.clear()
            continue
        if current is None:
            raise ValueError(f"field outside service: {line}")
        if " " not in line:
            raise ValueError(f"missing field value: {line}")
        key, value = line.split(None, 1)
        if key not in _REPEATABLE_FIELDS:
            if key in seen_fields:
                raise ValueError(f"duplicate field {key!r}")
            seen_fields.add(key)
        if key == "handler":
            if current.signature == "variable":
                raise ValueError("a data export has no handler")
            current.handler = value
        elif key == "provider":
            if current.signature != "variable":
                raise ValueError("only a data export may declare a provider")
            current.provider = value
        elif key == "before":
            if current.callback:
                raise ValueError("a callback task has no before hook")
            _validate_before(value, current.signature)
            current.before = value
        elif key == "status":
            if value not in STATUS_VALUES:
                raise ValueError(f"unknown status {value!r}")
            current.status = value
        elif key == "alias":
            current.aliases.append(value)
        elif key == "fails":
            current.fails = value
        elif key == "ref":
            current.ref = value
        elif key == "test":
            current.tests.append(value)
        elif key == "note":
            pass
        else:
            raise ValueError(f"unknown field {key!r}")
    for svc in services:
        if svc.signature == "variable":
            if not svc.provider or not svc.status:
                raise ValueError(f"incomplete service {svc.key}")
        elif not svc.handler or not svc.status:
            raise ValueError(f"incomplete service {svc.key}")
    return services


def build_runtime_inventory(root: Path) -> RuntimeInventory:
    path = root / SERVICES_REL
    services = parse_services_text(path.read_text(encoding="utf-8"))
    by_status: dict[str, int] = defaultdict(int)
    libraries: dict[str, int] = defaultdict(int)
    aliases: list[dict[str, str]] = []
    for svc in services:
        by_status[svc.status] += 1
        libraries[svc.library] += 1
        for alias in svc.aliases:
            aliases.append({
                "alias": alias,
                "canonical": svc.key,
                "symbol": svc.symbol,
            })
    # Independently verified: registry documents zero acceptance unless a future
    # field appears; do not invent. Track explicit empty list.
    independently_verified: list[str] = []
    notes = [
        "Status values are registry contracts for synthetic guests, not Xbox compatibility.",
        "API-set aliases are counted separately from canonical services.",
        "Independently verified remains empty until an acceptance process records it; not inferred.",
        "docs/runtime/services.md counts are generated; this tool re-parses services.txt.",
        "A before field records a catalogue pre-handler hook; the Rust generator owns hook validation.",
        "The callback flag records a callback-task service declared by the catalogue.",
        "The module_service flag records a service carrying its own import registry context.",
    ]
    return RuntimeInventory(
        service_count=len(services),
        by_status=dict(sorted(by_status.items())),
        implemented=sorted(s.key for s in services if s.status == "implemented"),
        partial=sorted(s.key for s in services if s.status == "partial"),
        stub=sorted(s.key for s in services if s.status == "stub"),
        independently_verified=independently_verified,
        aliases=sorted(aliases, key=lambda a: (a["alias"], a["canonical"])),
        alias_count=len(aliases),
        libraries=dict(sorted(libraries.items())),
        services=[asdict(s) for s in services],
        notes=notes,
    )


def compact_runtime(inv: RuntimeInventory) -> str:
    return (
        f"services={inv.service_count} "
        f"implemented={inv.by_status.get('implemented', 0)} "
        f"partial={inv.by_status.get('partial', 0)} "
        f"stub={inv.by_status.get('stub', 0)} "
        f"aliases={inv.alias_count} "
        f"verified={len(inv.independently_verified)}\n"
    )


def dumps_runtime(inv: RuntimeInventory, *, include_services: bool = True) -> str:
    data = inv.to_dict()
    if not include_services:
        data.pop("services", None)
    return json.dumps(data, indent=2, sort_keys=True) + "\n"
