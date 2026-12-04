/* Original COM activation witness for the two observed Gaming
 * Services classes. Uses only the documented COM ABI and no private methods. */
#define COBJMACROS
#include <windows.h>
#include <objbase.h>
#include <stdio.h>

static const GUID wnf_class = {
    0x42a916ac, 0x911d, 0x47db, {0x86, 0x76, 0x88, 0x62, 0xec, 0x17, 0xcc, 0x54}
};
static const GUID wnf_interface = {
    0xef8615e3, 0xb070, 0x48de, {0xb1, 0x15, 0x30, 0x2f, 0xf9, 0xa8, 0xa1, 0xb8}
};
static const GUID telemetry_class = {
    0x834366da, 0x2d43, 0x4fe3, {0x8d, 0xcd, 0x42, 0xff, 0x22, 0x74, 0xbd, 0x0d}
};
static const GUID telemetry_interface = {
    0xd8adeeb3, 0x9e06, 0x4568, {0xa6, 0x34, 0xd5, 0xe8, 0xdd, 0x18, 0x43, 0xee}
};

static void probe(const char *name, const GUID *clsid, const GUID *iid, DWORD context)
{
    IClassFactory *factory = NULL;
    IUnknown *object = NULL;
    IUnknown *identity = NULL;
    HRESULT hr;

    hr = CoGetClassObject(clsid, context, NULL, &IID_IClassFactory, (void **)&factory);
    printf("%s class_factory context=0x%lx hr=0x%08lx returned=%u\n",
           name, (unsigned long)context, (unsigned long)(DWORD)hr, factory != NULL);
    if (factory != NULL)
        IClassFactory_Release(factory);

    hr = CoCreateInstance(clsid, NULL, context, iid, (void **)&object);
    printf("%s activate context=0x%lx hr=0x%08lx returned=%u\n",
           name, (unsigned long)context, (unsigned long)(DWORD)hr, object != NULL);
    if (FAILED(hr) || object == NULL) {
        if (object != NULL)
            IUnknown_Release(object);
        return;
    }

    /* Every COM interface begins with IUnknown. Do not call private slots. */
    hr = IUnknown_QueryInterface(object, &IID_IUnknown, (void **)&identity);
    printf("%s query_iunknown hr=0x%08lx returned=%u\n",
           name, (unsigned long)(DWORD)hr, identity != NULL);
    if (identity != NULL) {
        /* The returned count is implementation-specific; only balance calls. */
        IUnknown_AddRef(identity);
        IUnknown_Release(identity);
        IUnknown_Release(identity);
    }
    IUnknown_Release(object);
}

int main(void)
{
    HRESULT hr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    printf("com_initialize_mta hr=0x%08lx\n", (unsigned long)(DWORD)hr);
    if (FAILED(hr))
        return 1;

    probe("gamewnf", &wnf_class, &wnf_interface, CLSCTX_LOCAL_SERVER);
    probe("telemetry", &telemetry_class, &telemetry_interface,
          CLSCTX_INPROC_SERVER | CLSCTX_LOCAL_SERVER);
    CoUninitialize();
    return 0;
}
