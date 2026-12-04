# Experimental public MSXML 6 subset (Phoenix LVI)

Opt-in with `XENORA_PUBLIC_MSXML=1` for original authored programs, with the
`native-xsd` feature. This is independent of the synthetic fixture GUIDs.
`XENORA_MSXML_TRACE=1` logs slot results. No proprietary binaries are bundled.

Public class IDs and inherited ABI: Microsoft MSXML 6 GUID and interface
references and the public MSXML 6 IDL. SchemaCollection has 14 slots;
Document3 has 84 slots. Only the documented subset below has implemented
semantics; other slots deliberately return E_NOTIMPL.

- IUnknown and class factories reuse the bounded fixture lifetime machinery.
- IDispatch exposes zero type-info count; name lookup and Invoke remain absent.
- Schema add supports a same-apartment DOM object in a Win64 VARIANT. URL
  loading, same-namespace merges, enumeration, SOM and collection v2 remain absent.
- Collection get/remove are deprecated and unimplemented in MSXML 6.
- Count, namespace lookup, disjoint atomic addCollection are implemented.
  Namespace enumeration uses the backend's sorted key order.
- DOM loadXML parses original in-memory XML via libxml2, optionally validates
  against an attached cache, clears on failure, and returns VARIANT_BOOL.
- Schema attachment retains a reference, and release/retirement balances it.
- Only synchronous, non-external XML loading is supported. The native backend
  retains its original restrictions on declarations, DTD, external imports,
  schema composition and document size. No unrestricted host paths or network.
- General XPath, node and parse-error objects, explicit validate(), general
  IDispatch, file/URL loading and schema collection v2 are not implemented.
- No change to COM initialization policy, authorization or application identity.

References:
https://learn.microsoft.com/en-us/previous-versions/windows/desktop/ms764622(v=vs.85)
https://learn.microsoft.com/en-us/previous-versions/windows/desktop/ms764623(v=vs.85)
https://learn.microsoft.com/en-us/previous-versions/windows/desktop/ms754585(v=vs.85)
https://learn.microsoft.com/en-us/previous-versions/windows/desktop/ms764692(v=vs.85)
https://learn.microsoft.com/en-us/previous-versions/windows/desktop/ms755657(v=vs.85)
https://learn.microsoft.com/en-us/previous-versions/windows/desktop/ms765383(v=vs.85)
