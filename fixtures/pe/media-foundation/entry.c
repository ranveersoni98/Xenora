// SPDX-License-Identifier: GPL-3.0-or-later
// Original freestanding Win64 media playback witness.
#include "media-fixture.h"
typedef unsigned char BYTE;
typedef unsigned short WORD;
typedef unsigned int UINT;
typedef unsigned long long U64;
typedef long long I64;
typedef U64 (*Method)(U64, ...);
typedef struct { Method *vt; } Object;
typedef struct { UINT a; WORD b,c; BYTE d[8]; } GUID;
typedef struct { WORD type, reserved[3]; U64 value, tail; } Variant;
#define CALL(obj, slot, ...) ((obj)->vt[slot]((U64)(obj), __VA_ARGS__))
#define RELEASE(obj) CALL(obj, 2, 0ULL)
#define CHECK(x) do { if (!(x)) ExitProcess(__LINE__); } while (0)
#define IMPORT __declspec(dllimport)
#define VIDEO 0xfffffffcu
#define AUDIO 0xfffffffdu
#define ALL 0xfffffffeu
#define SOURCE 0xffffffffu
#define EOS 2u
#define TYPE_CHANGED 0x20u
#define E_POINTER 0x80004003u
#define E_INVALIDARG 0x80070057u
#define E_ACCESSDENIED 0x80070005u
#define FILE_NOT_FOUND 0x80070002u
#define PATH_NOT_FOUND 0x80070003u
#define MF_E_INVALIDMEDIATYPE 0xc00d36b4u
#define MF_E_BUFFERTOOSMALL 0xc00d36b1u
#define MF_E_PLATFORM_NOT_INITIALIZED 0xc00d36b0u
#define MF_E_INVALIDSTREAMNUMBER 0xc00d36b3u
#define MF_E_INVALIDREQUEST 0xc00d36b2u
#define MEDIA_GUID(value) {value,0,0x10,{0x80,0,0,0xaa,0,0x38,0x9b,0x71}}
static const GUID zero = {0};
static const GUID major = {0x48eba18e,0xf8c9,0x4687,{0xbf,0x11,0x0a,0x74,0xc9,0xf9,0x6a,0x8f}};
static const GUID subtype = {0xf7e34c9a,0x42e8,0x4714,{0xb7,0x4b,0xcb,0x29,0xd7,0x2c,0x35,0xe5}};
static const GUID video_guid = MEDIA_GUID(0x73646976);
static const GUID audio_guid = MEDIA_GUID(0x73647561);
static const GUID rgb32 = MEDIA_GUID(22);
static const GUID argb32 = MEDIA_GUID(21);
static const GUID pcm = MEDIA_GUID(1);
static const GUID float_pcm = MEDIA_GUID(3);
static const GUID aac = MEDIA_GUID(0x1610);
static const GUID h264 = MEDIA_GUID(0x34363248);
static const GUID duration = {0x6c990d33,0xbb8e,0x477a,{0x85,0x98,0x0d,0x5d,0x96,0xfc,0xd8,0x8a}};
// Public Win32 Media Foundation attribute GUIDs.
static const GUID frame_size = {0x1652c33d,0xd6b2,0x4012,{0xb8,0x34,0x72,0x03,0x08,0x49,0xa3,0x7d}};
static const GUID frame_rate = {0xc459a2e8,0x3d2c,0x4e44,{0xb1,0x32,0xfe,0xe5,0x15,0x6c,0x7b,0xb0}};
static const GUID audio_rate = {0x5faeeae7,0x0290,0x4c31,{0x9e,0x8a,0xc5,0x34,0xf6,0x8d,0x9d,0xba}};
static const GUID channels = {0x37e48bf5,0x645e,0x4c5b,{0x89,0xde,0xad,0xa9,0xe2,0x9b,0x69,0x6a}};
static const GUID bits = {0xf2deb57f,0x40fa,0x4764,{0xaa,0x33,0xed,0x4f,0x2d,0x1f,0xf6,0x69}};
static const GUID alignment = {0x322de230,0x9eeb,0x43bd,{0xab,0x7a,0xff,0x41,0x22,0x51,0x54,0x1d}};
static const GUID average_bytes = {0x1aab75c8,0xcfef,0x451c,{0xab,0x95,0xac,0x03,0x4b,0x8e,0x17,0x31}};
static const GUID independent = {0xc9173739,0x5e56,0x461c,{0xb7,0x13,0x46,0xfb,0x99,0x5c,0xb9,0x5f}};
static const GUID iid_buffer = {0x045fa593,0x8799,0x42b8,{0xbc,0x8d,0x89,0x68,0xc6,0x45,0x35,0x07}};
static const GUID iid_sample = {0xc40a00f2,0xb93a,0x4d80,{0xae,0x8c,0x5a,0x1c,0x63,0x4f,0x58,0xe4}};
static const GUID clsid = {0xbcde0395,0xe52f,0x467c,{0x8e,0x3d,0xc4,0x57,0x92,0x91,0x69,0x2e}};
static const GUID enumerator_iid = {0xa95664d2,0x9614,0x4f35,{0xa7,0x46,0xde,0x8d,0xb6,0x36,0x17,0xe6}};
static const GUID client_iid = {0x1cb9ad4c,0xdbfa,0x4c32,{0xb1,0x78,0xc2,0xf5,0x68,0xa7,0x03,0xb2}};
static const GUID render_iid = {0xf294acfc,0x3146,0x4483,{0xa7,0xbf,0xad,0xdc,0xa7,0xc2,0x60,0xe2}};
static const GUID clock_iid = {0xcd63314f,0x3fba,0x4a1b,{0x81,0x2c,0xef,0x96,0x35,0x87,0x28,0xe7}};
static const GUID factory4 = {0x1bc6ea02,0xef36,0x464f,{0xbf,0x0c,0x21,0xca,0x39,0xe5,0x16,0x8a}};
static const GUID surface = {0xcafcb56c,0x6ac3,0x4889,{0xbf,0x47,0x9e,0x23,0xbb,0xd2,0x60,0xec}};
static const GUID swapchain3 = {0x94d99bdb,0xf1f8,0x4ab0,{0xb2,0x36,0x7d,0xa0,0x17,0x0e,0xda,0xb1}};
static const WORD path[] = {'C',':','\\','e','c','h','o','.','m','p','4',0};
static const WORD traversal[] = {'C',':','\\','.','.','\\','e','c','h','o','.','m','p','4',0};
static const WORD network[] = {'h','t','t','p',':','/','/','x',0};
static const WORD window_name[] = {'M','F',0};
#pragma pack(push, 1)
typedef struct { WORD tag,channels; UINT rate,avg; WORD align,bits,extra; } WaveFormat;
#pragma pack(pop)
typedef struct {
    UINT size, style;
    I64 (*proc)(U64,UINT,U64,I64);
    int class_extra, window_extra;
    U64 instance, icon, cursor, background;
    const WORD *menu_name, *class_name;
    U64 small_icon;
} WindowClass;
typedef struct { UINT width,height,format,stereo,samples,quality,usage,count,scaling,effect,alpha,flags; } SwapDesc;
_Static_assert(sizeof(Variant)==24 && sizeof(WaveFormat)==18 && sizeof(WindowClass)==80 && sizeof(SwapDesc)==48, "Win64 structures");

IMPORT void __declspec(noreturn) ExitProcess(UINT);
IMPORT void Sleep(UINT);
IMPORT U64 CreateFileW(const WORD*,UINT,UINT,void*,UINT,UINT,U64);
IMPORT UINT WriteFile(U64,const void*,UINT,UINT*,void*);
IMPORT UINT CloseHandle(U64);
IMPORT UINT MFStartup(UINT,UINT);
IMPORT UINT MFShutdown(void);
IMPORT UINT MFCreateMediaType(Object**);
IMPORT UINT MFCreateMemoryBuffer(UINT,Object**);
IMPORT UINT MFCreateAlignedMemoryBuffer(UINT,UINT,Object**);
IMPORT UINT MFCreateSample(Object**);
IMPORT UINT MFCreateFile(UINT,UINT,UINT,const WORD*,Object**);
IMPORT UINT MFCreateSourceReaderFromURL(const WORD*,Object*,Object**);
IMPORT UINT MFCreateSourceReaderFromByteStream(Object*,Object*,Object**);
IMPORT UINT CoInitializeEx(void*,UINT);
IMPORT void CoUninitialize(void);
IMPORT UINT CoCreateInstance(const GUID*,void*,UINT,const GUID*,void**);
IMPORT WORD RegisterClassExW(const WindowClass*);
IMPORT U64 CreateWindowExW(UINT,const WORD*,const WORD*,UINT,int,int,int,int,U64,U64,U64,void*);
IMPORT I64 DefWindowProcW(U64,UINT,U64,I64);
IMPORT UINT DestroyWindow(U64);
IMPORT UINT CreateDXGIFactory2(UINT,const GUID*,Object**);
IMPORT UINT XenoraCreateDevice(U64*);
IMPORT UINT XenoraCreateCommandQueue(U64,UINT,U64*);
IMPORT UINT XenoraCreateCommandAllocator(U64,UINT,U64*);
IMPORT UINT XenoraCreateCommandList(U64,U64,UINT,U64*);
IMPORT UINT XenoraCreateBuffer(U64,U64,U64,U64*);
IMPORT UINT XenoraCreateTexture2D(U64,UINT,UINT,UINT,U64,U64*);
IMPORT UINT XenoraCreateDescriptorHeap(U64,UINT,UINT,U64*);
IMPORT UINT XenoraCreateShaderResourceView(U64,U64,UINT,U64,UINT);
IMPORT UINT XenoraCreateSampler(U64,U64,UINT,UINT,UINT,UINT,UINT);
IMPORT UINT XenoraCreateRootSignatureRts0(U64,U64,UINT,U64*);
IMPORT UINT XenoraSetDescriptorHeaps(U64,U64,U64);
IMPORT UINT XenoraSetGraphicsRootSignature(U64,U64);
IMPORT UINT XenoraSetGraphicsRootDescriptorTable(U64,UINT,U64,UINT);
IMPORT UINT XenoraSetRenderTarget(U64,U64,UINT);
IMPORT UINT XenoraSetViewport(U64,UINT,UINT);
IMPORT UINT XenoraSetVertexBuffer(U64,UINT,U64,U64,U64);
IMPORT UINT XenoraDraw(U64,UINT,UINT,U64);
IMPORT UINT XenoraCloseCommandList(U64);
IMPORT UINT XenoraExecuteCommandLists(U64,U64);
IMPORT UINT XenoraDestroyCommandList(U64);
IMPORT UINT XenoraDestroyResource(U64);
IMPORT UINT XenoraDestroyCommandQueue(U64);

static void stage_media(void) {
    U64 file = CreateFileW(path,0x40000000u,0,0,2,0,0);
    UINT written=0;
    CHECK(file!=~0ULL && file);
    CHECK(WriteFile(file,media_fixture,sizeof(media_fixture),&written,0) && written==sizeof(media_fixture));
    CHECK(CloseHandle(file));
}

static int guid_equal(const GUID *a,const GUID *b) {
    const BYTE *left=(const BYTE*)a, *right=(const BYTE*)b;
    for (UINT i=0;i<sizeof(GUID);++i) if (left[i]!=right[i]) return 0;
    return 1;
}

static void fill_buffer(Object *buffer,UINT capacity,UINT count,BYTE first,UINT mask) {
    UINT max=0, current=1;
    BYTE *data=0;
    CHECK(CALL(buffer,7,&max)==0 && max==capacity);
    CHECK(CALL(buffer,5,&current)==0 && current==0);
    CHECK(CALL(buffer,3,0ULL,0ULL,0ULL)==E_POINTER);
    CHECK(CALL(buffer,3,&data,&max,&current)==0 && data && max==capacity && current==0);
    CHECK(((U64)data & mask)==0);
    for (UINT i=0;i<count;++i) data[i]=first+i;
    CHECK(CALL(buffer,6,capacity+1)==E_INVALIDARG);
    CHECK(CALL(buffer,6,count)==0);
    CHECK(CALL(buffer,4,0ULL)==0);
    CHECK(CALL(buffer,5,&current)==0 && current==count);
}

static void check_buffer(Object *buffer) {
    BYTE *data=0;
    UINT length=0;
    CHECK(CALL(buffer,3,&data,0ULL,&length)==0 && length==7);
    for (UINT i=0;i<7;++i) CHECK(data[i]==0x41+i);
    CHECK(CALL(buffer,4,0ULL)==0);
}

static void verify_attribute_values(Object *attrs, Object *other) {
    static const GUID double_key={0x11111111,0x2222,0x3333,{0x44,0x55,0x66,0x77,0x88,0x99,0xaa,0xbb}};
    static const GUID string_key={0x22222222,0x3333,0x4444,{0x55,0x66,0x77,0x88,0x99,0xaa,0xbb,0xcc}};
    static const GUID blob_key={0x33333333,0x4444,0x5555,{0x66,0x77,0x88,0x99,0xaa,0xbb,0xcc,0xdd}};
    static const GUID uint_key={0x44444444,0x5555,0x6666,{0x77,0x88,0x99,0xaa,0xbb,0xcc,0xdd,0xee}};
    WORD text[]={'h','e','l','l','o',0}, copied[8];
    BYTE blob[]={9,8,7}, copied_blob[3];
    UINT len=0,size=0,count=0,same=0;
    U64 bits=0;
    Variant item={19,{0,0,0},19,0};
    union { U64 u; double d; } value={0};
    // SetDouble takes the value in XMM2 by position (object, key, double).
    CHECK(CALL(attrs,23,&double_key,2.5)==0);
    CHECK(CALL(attrs,9,&double_key,&bits)==0);
    value.u=bits;
    CHECK(value.d==2.5);
    CHECK(CALL(attrs,25,&string_key,text)==0);
    CHECK(CALL(attrs,11,&string_key,&len)==0 && len==5);
    CHECK(CALL(attrs,12,&string_key,(UINT)sizeof(copied),copied,&len)==0 && len==5);
    for (UINT i=0;i<5;++i) CHECK(copied[i]==text[i]);
    CHECK(CALL(attrs,26,&blob_key,blob,sizeof(blob))==0);
    CHECK(CALL(attrs,14,&blob_key,&size)==0 && size==sizeof(blob));
    CHECK(CALL(attrs,15,&blob_key,(UINT)sizeof(copied_blob),copied_blob,&len)==0 && len==sizeof(blob));
    for (UINT i=0;i<sizeof(blob);++i) CHECK(copied_blob[i]==blob[i]);
    CHECK(CALL(attrs,21,&uint_key,19u)==0);
    CHECK(CALL(attrs,5,&uint_key,&item,&same)==0 && same==1);
    item.value=20;
    CHECK(CALL(attrs,5,&uint_key,&item,&same)==0 && same==0);
    CHECK(CALL(attrs,30,&count)==0 && count==4);
    CHECK(CALL(attrs,28,0ULL)==0 && CALL(attrs,28,0ULL)==0);
    CHECK(CALL(attrs,32,other)==0);
    CHECK(CALL(attrs,6,other,0u,&same)==0 && same==1);
    CHECK(CALL(attrs,29,0ULL)==0 && CALL(attrs,29,0ULL)==0);
    CHECK(CALL(attrs,29,0ULL)!=0);
}

static void verify_objects(void) {
    Object *a=0,*b=0,*copy=0,*sample=0,*query=0,*original=0,*contiguous=0;
    UINT count=0,total=0;
    I64 sample_time=0,sample_duration=0;
    CHECK(MFCreateMemoryBuffer(12,0)==E_POINTER);
    CHECK(MFCreateSample(0)==E_POINTER);
    CHECK(MFCreateMemoryBuffer(12,&a)==0 && a);
    // MF_64_BYTE_ALIGNMENT is the address mask 63.
    CHECK(MFCreateAlignedMemoryBuffer(16,63,&b)==0 && b);
    CHECK(CALL(a,0,&iid_buffer,&query)==0 && query==a);
    CHECK(RELEASE(query)==1);
    fill_buffer(a,12,3,0x41,0);
    fill_buffer(b,16,4,0x44,63);
    CHECK(MFCreateSample(&sample)==0 && sample);
    CHECK(CALL(sample,0,&iid_sample,&query)==0 && query==sample);
    CHECK(RELEASE(query)==1);
    // A media type is an attribute store with doubles, strings and blobs,
    // comparison and locking.
    Object *media=0,*media_copy=0;
    CHECK(MFCreateMediaType(&media)==0 && media);
    CHECK(MFCreateMediaType(&media_copy)==0 && media_copy);
    verify_attribute_values(media,media_copy);
    CHECK(RELEASE(media_copy)==0);
    CHECK(RELEASE(media)==0);
    CHECK(CALL(sample,36,(I64)-123456)==0);
    CHECK(CALL(sample,35,&sample_time)==0 && sample_time==-123456);
    CHECK(CALL(sample,38,(I64)234567)==0);
    CHECK(CALL(sample,37,&sample_duration)==0 && sample_duration==234567);
    CHECK(CALL(sample,42,a)==0 && CALL(sample,42,b)==0);
    CHECK(CALL(sample,39,&count)==0 && count==2);
    CHECK(CALL(sample,45,&total)==0 && total==7);
    CHECK(CALL(sample,40,1u,&original)==0 && original==b);
    CHECK(RELEASE(original)==2);
    CHECK(CALL(sample,40,2u,&original)!=0 && !original);
    CHECK(MFCreateMemoryBuffer(6,&copy)==0);
    CHECK(CALL(sample,46,copy)==MF_E_BUFFERTOOSMALL);
    CHECK(RELEASE(copy)==0);
    CHECK(MFCreateMemoryBuffer(9,&copy)==0);
    CHECK(CALL(sample,46,copy)==0);
    check_buffer(copy);
    CHECK(RELEASE(copy)==0);
    // Conversion replaces both original buffers with one contiguous buffer.
    CHECK(CALL(sample,41,&contiguous)==0 && contiguous);
    CHECK(CALL(sample,39,&count)==0 && count==1);
    CHECK(CALL(sample,45,&total)==0 && total==7);
    check_buffer(contiguous);
    CHECK(RELEASE(a)==0 && RELEASE(b)==0);
    CHECK(RELEASE(contiguous)==1);
    CHECK(RELEASE(sample)==0);
}

static void verify_byte_stream(Object *stream) {
    UINT caps=0,read=0,end=1;
    U64 length=0,pos=0;
    BYTE header[8];
    CHECK(CALL(stream,3,&caps)==0 && (caps&5u)==5u);
    CHECK(CALL(stream,4,&length)==0 && length==sizeof(media_fixture));
    CHECK(CALL(stream,6,&pos)==0 && pos==0);
    CHECK(CALL(stream,8,&end)==0 && !end);
    CHECK(CALL(stream,9,header,sizeof(header),&read)==0 && read==sizeof(header));
    for (UINT i=0;i<sizeof(header);++i) CHECK(header[i]==media_fixture[i]);
    CHECK(CALL(stream,6,&pos)==0 && pos==sizeof(header));
    // Seek relative to current then confirm end-of-stream is a Win32 BOOL.
    CHECK(CALL(stream,15,1u,(I64)-4,0u,&pos)==0 && pos==4);
    CHECK(CALL(stream,7,length)==0);
    CHECK(CALL(stream,8,&end)==0 && end==1);
    CHECK(CALL(stream,9,header,sizeof(header),&read)==0 && read==0);
    CHECK(CALL(stream,15,0u,0ULL,0u,&pos)==0 && pos==0);
}

static Object *sample_buffer(Object *sample, BYTE **data, UINT *length) {
    UINT count=0, total=0;
    Object *buffer=0;
    CHECK(CALL(sample,39,&count)==0 && count>0);
    CHECK(CALL(sample,45,&total)==0 && total>0);
    CHECK(CALL(sample,41,&buffer)==0 && buffer);
    CHECK(CALL(buffer,3,data,0ULL,length)==0 && *data && *length==total);
    return buffer;
}

static void unlock_sample(Object *sample,Object *buffer) {
    CHECK(CALL(buffer,4,0ULL)==0);
    RELEASE(buffer);
    CHECK(RELEASE(sample)==0);
}

static Object *read_sample(Object *reader,UINT stream,U64 *time,UINT *flags) {
    Object *sample=0;
    UINT actual=0xffffffffu;
    *flags=0;
    CHECK(CALL(reader,9,stream,0u,&actual,flags,time,&sample)==0);
    CHECK(actual!=0xffffffffu);
    if (*flags & EOS) {
        CHECK(!sample);
        return 0;
    }
    CHECK(sample);
    U64 sample_time=~0ULL;
    CHECK(CALL(sample,35,&sample_time)==0 && sample_time==*time);
    return sample;
}

static void check_guid_attribute(Object *type,const GUID *key,const GUID *expected) {
    GUID value;
    CHECK(CALL(type,10,key,&value)==0 && guid_equal(&value,expected));
}

static void check_uint32_attribute(Object *type,const GUID *key,UINT expected) {
    UINT value=0;
    CHECK(CALL(type,7,key,&value)==0 && value==expected);
}

static void check_native_types(Object *reader) {
    Object *type=0;
    CHECK(CALL(reader,5,VIDEO,0u,&type)==0 && type);
    check_guid_attribute(type,&major,&video_guid);
    check_guid_attribute(type,&subtype,&h264);
    CHECK(RELEASE(type)==0);
    CHECK(CALL(reader,5,AUDIO,0u,&type)==0 && type);
    check_guid_attribute(type,&major,&audio_guid);
    check_guid_attribute(type,&subtype,&aac);
    CHECK(RELEASE(type)==0);
}

static void select_type(Object *reader,UINT stream,const GUID *kind,const GUID *format) {
    Object *type=0;
    CHECK(MFCreateMediaType(&type)==0 && type);
    CHECK(CALL(type,24,&major,kind)==0);
    CHECK(CALL(type,24,&subtype,&h264)==0);
    CHECK(CALL(reader,7,stream,0ULL,type)==MF_E_INVALIDMEDIATYPE);
    CHECK(CALL(type,24,&subtype,format)==0);
    CHECK(CALL(reader,7,stream,0ULL,type)==0);
    CHECK(RELEASE(type)==0);
    CHECK(CALL(reader,6,stream,&type)==0 && type);
    check_guid_attribute(type,&major,kind);
    check_guid_attribute(type,&subtype,format);
    check_uint32_attribute(type,&independent,1);
    if (stream==VIDEO) {
        U64 size=0,fps=0;
        CHECK(CALL(type,8,&frame_size,&size)==0 && size==(32ULL<<32|32));
        CHECK(CALL(type,8,&frame_rate,&fps)==0 && fps==(30ULL<<32|1));
    } else {
        UINT bytes_per_sample=guid_equal(format,&float_pcm)?4:2;
        check_uint32_attribute(type,&audio_rate,48000);
        check_uint32_attribute(type,&channels,2);
        check_uint32_attribute(type,&bits,8*bytes_per_sample);
        check_uint32_attribute(type,&alignment,2*bytes_per_sample);
        check_uint32_attribute(type,&average_bytes,48000*2*bytes_per_sample);
    }
    CHECK(RELEASE(type)==0);
}

static void check_current_type(Object *reader,UINT stream,const GUID *format) {
    Object *type=0;
    CHECK(CALL(reader,6,stream,&type)==0 && type);
    check_guid_attribute(type,&subtype,format);
    if (stream==AUDIO) {
        UINT bytes_per_sample=guid_equal(format,&float_pcm)?4:2;
        check_uint32_attribute(type,&audio_rate,48000);
        check_uint32_attribute(type,&channels,2);
        check_uint32_attribute(type,&bits,bytes_per_sample*8);
        check_uint32_attribute(type,&alignment,bytes_per_sample*2);
        check_uint32_attribute(type,&average_bytes,48000*2*bytes_per_sample);
    } else {
        U64 size=0,fps=0;
        CHECK(CALL(type,8,&frame_size,&size)==0 && size==(32ULL<<32|32));
        CHECK(CALL(type,8,&frame_rate,&fps)==0 && fps==(30ULL<<32|1));
    }
    CHECK(RELEASE(type)==0);
}

static void set_audio_layout(Object *type,UINT bytes_per_sample) {
    CHECK(CALL(type,21,&bits,8*bytes_per_sample)==0);
    CHECK(CALL(type,21,&alignment,2*bytes_per_sample)==0);
    CHECK(CALL(type,21,&average_bytes,48000*2*bytes_per_sample)==0);
}

static void verify_type_constraints(Object *reader) {
    Object *type=0;
    CHECK(MFCreateMediaType(&type)==0 && type);
    CHECK(CALL(type,24,&major,&audio_guid)==0);
    CHECK(CALL(type,24,&subtype,&pcm)==0);
    CHECK(CALL(type,21,&audio_rate,48000u)==0);
    CHECK(CALL(type,21,&channels,2u)==0);
    CHECK(CALL(type,21,&independent,1u)==0);
    set_audio_layout(type,2);
    CHECK(CALL(reader,7,AUDIO,0ULL,type)==0);
    check_current_type(reader,AUDIO,&pcm);

    CHECK(CALL(type,21,&audio_rate,44100u)==0);
    CHECK(CALL(reader,7,AUDIO,0ULL,type)==MF_E_INVALIDMEDIATYPE);
    check_current_type(reader,AUDIO,&pcm);
    CHECK(CALL(type,21,&audio_rate,48000u)==0);
    CHECK(CALL(type,21,&bits,24u)==0);
    CHECK(CALL(reader,7,AUDIO,0ULL,type)==MF_E_INVALIDMEDIATYPE);
    check_current_type(reader,AUDIO,&pcm);
    CHECK(CALL(type,21,&bits,16u)==0);
    // The numeric value must also have the public UINT32 attribute type.
    CHECK(CALL(type,22,&audio_rate,48000ULL)==0);
    CHECK(CALL(reader,7,AUDIO,0ULL,type)==MF_E_INVALIDMEDIATYPE);
    check_current_type(reader,AUDIO,&pcm);
    CHECK(CALL(type,21,&audio_rate,48000u)==0);

    CHECK(CALL(type,24,&subtype,&float_pcm)==0);
    CHECK(CALL(reader,7,AUDIO,0ULL,type)==MF_E_INVALIDMEDIATYPE);
    check_current_type(reader,AUDIO,&pcm);
    set_audio_layout(type,4);
    CHECK(CALL(reader,7,AUDIO,0ULL,type)==0);
    check_current_type(reader,AUDIO,&float_pcm);
    CHECK(CALL(type,24,&subtype,&pcm)==0);
    set_audio_layout(type,2);
    CHECK(CALL(reader,7,AUDIO,0ULL,type)==0);
    check_current_type(reader,AUDIO,&pcm);
    CHECK(RELEASE(type)==0);

    CHECK(MFCreateMediaType(&type)==0 && type);
    CHECK(CALL(type,24,&major,&video_guid)==0);
    CHECK(CALL(type,24,&subtype,&rgb32)==0);
    CHECK(CALL(type,22,&frame_size,32ULL<<32|32)==0);
    CHECK(CALL(type,22,&frame_rate,30ULL<<32|1)==0);
    CHECK(CALL(type,21,&independent,1u)==0);
    CHECK(CALL(reader,7,VIDEO,0ULL,type)==0);
    check_current_type(reader,VIDEO,&rgb32);
    CHECK(CALL(type,24,&subtype,&argb32)==0);
    CHECK(CALL(type,22,&frame_size,64ULL<<32|32)==0);
    CHECK(CALL(reader,7,VIDEO,0ULL,type)==MF_E_INVALIDMEDIATYPE);
    check_current_type(reader,VIDEO,&rgb32);
    CHECK(CALL(type,22,&frame_size,32ULL<<32|32)==0);
    CHECK(CALL(type,22,&frame_rate,60ULL<<32|1)==0);
    CHECK(CALL(reader,7,VIDEO,0ULL,type)==MF_E_INVALIDMEDIATYPE);
    check_current_type(reader,VIDEO,&rgb32);
    CHECK(CALL(type,22,&frame_rate,30ULL<<32|1)==0);
    CHECK(CALL(reader,7,VIDEO,0ULL,type)==0);
    check_current_type(reader,VIDEO,&argb32);
    CHECK(CALL(type,24,&subtype,&rgb32)==0);
    CHECK(CALL(reader,7,VIDEO,0ULL,type)==0);
    check_current_type(reader,VIDEO,&rgb32);
    CHECK(RELEASE(type)==0);
}

static void verify_any_stream(Object *reader) {
    UINT selected=1,actual=0,flags=0;
    U64 time=0,last=0;
    Object *sample=0;
    CHECK(CALL(reader,4,ALL,0u)==0);
    CHECK(CALL(reader,3,VIDEO,&selected)==0 && !selected);
    CHECK(CALL(reader,3,AUDIO,&selected)==0 && !selected);
    CHECK(CALL(reader,9,ALL,0u,&actual,&flags,&time,&sample)==MF_E_INVALIDREQUEST);
    CHECK(!sample);
    CHECK(CALL(reader,4,ALL,1u)==0);
    CHECK(CALL(reader,3,VIDEO,&selected)==0 && selected);
    CHECK(CALL(reader,3,AUDIO,&selected)==0 && selected);
    UINT video_count=0,audio_count=0,previous=0,finished=0;
    for (UINT i=0;i<100;++i) {
        CHECK(CALL(reader,9,ALL,0u,&actual,&flags,&time,&sample)==0);
        if (flags&EOS) {
            CHECK(!sample);
            finished=1;
            break;
        }
        CHECK(sample && (actual==0 || actual==1));
        CHECK(time>=last);
        if (i==0) CHECK(actual==0 && time==0);
        if (i==1) CHECK(actual==1 && time==0);
        if (i>0 && time==last && actual!=previous) CHECK(previous==0 && actual==1);
        if (actual==0) {
            CHECK(time==(U64)video_count*10000000ULL/30);
            ++video_count;
        } else {
            ++audio_count;
        }
        U64 sample_time=~0ULL;
        CHECK(CALL(sample,35,&sample_time)==0 && sample_time==time);
        CHECK(RELEASE(sample)==0);
        last=time;
        previous=actual;
    }
    CHECK(finished && video_count==6 && audio_count>0);
    Variant rewind={20,{0,0,0},0,0};
    CHECK(CALL(reader,8,&zero,&rewind)==0);
}

static void verify_type_changes(Object *reader) {
    UINT flags=0,len=0;
    U64 time=0;
    BYTE *data=0;
    // Switch from the initial PCM16 and RGB32 outputs to Float and ARGB32,
    // and verify the first sample of each new type announces the change.
    select_type(reader,AUDIO,&audio_guid,&float_pcm);
    select_type(reader,VIDEO,&video_guid,&argb32);
    Object *sample=read_sample(reader,AUDIO,&time,&flags);
    CHECK(sample && flags&TYPE_CHANGED);
    Object *buffer=sample_buffer(sample,&data,&len);
    CHECK(len>=8 && len%8==0);
    const UINT *words=(const UINT*)data;
    UINT finite_signal=0;
    for (UINT i=0;i<len/4;++i) {
        CHECK((words[i]&0x7f800000u)!=0x7f800000u);
        if ((words[i]&0x7fffffffu)>0x3a800000u) finite_signal=1;
    }
    CHECK(finite_signal);
    unlock_sample(sample,buffer);
    sample=read_sample(reader,AUDIO,&time,&flags);
    CHECK(sample && !(flags&TYPE_CHANGED));
    CHECK(RELEASE(sample)==0);
    sample=read_sample(reader,VIDEO,&time,&flags);
    CHECK(sample && flags&TYPE_CHANGED);
    buffer=sample_buffer(sample,&data,&len);
    CHECK(len==32*32*4);
    for (UINT i=3;i<len;i+=4) CHECK(data[i]==255);
    unlock_sample(sample,buffer);
    sample=read_sample(reader,VIDEO,&time,&flags);
    CHECK(sample && !(flags&TYPE_CHANGED));
    CHECK(RELEASE(sample)==0);
    select_type(reader,AUDIO,&audio_guid,&pcm);
    select_type(reader,VIDEO,&video_guid,&rgb32);
    // Return to the beginning for the full PCM16/RGB32 playback.
    Variant rewind={20,{0,0,0},0,0};
    CHECK(CALL(reader,8,&zero,&rewind)==0);
}

static BYTE audio[48000 * 4];
static UINT audio_length;
static void collect_audio(Object *reader) {
    U64 time=0, last=0;
    UINT flags=0;
    for (UINT i=0;i<100;++i) {
        Object *sample=read_sample(reader,AUDIO,&time,&flags);
        if (!sample) {
            CHECK(flags & EOS);
            CHECK(audio_length>=9300u*4 && audio_length<=10200u*4);
            return;
        }
        CHECK(time>=last);
        last=time;
        BYTE *data=0;
        UINT length=0;
        Object *buffer=sample_buffer(sample,&data,&length);
        CHECK(length%4==0 && length<=sizeof(audio)-audio_length);
        for (UINT j=0;j<length;++j) audio[audio_length+j]=data[j];
        audio_length+=length;
        unlock_sample(sample,buffer);
    }
    CHECK(0);
}

static Object *enumerator,*device,*client,*renderer,*clock;
static UINT capacity,audio_sent;
static void start_audio(void) {
    static const WaveFormat format={1,2,48000,192000,4,16,0};
    U64 frequency=0;
    CHECK(CoInitializeEx(0,0)==0);
    CHECK(CoCreateInstance(&clsid,0,1,&enumerator_iid,(void**)&enumerator)==0);
    CHECK(CALL(enumerator,4,0u,0u,&device)==0);
    CHECK(CALL(device,3,&client_iid,1u,0ULL,&client)==0);
    CHECK(CALL(client,3,0u,0u,100000ULL,0ULL,&format,0ULL)==0);
    CHECK(CALL(client,4,&capacity)==0 && capacity==480);
    CHECK(CALL(client,14,&render_iid,&renderer)==0);
    CHECK(CALL(client,14,&clock_iid,&clock)==0);
    CHECK(CALL(clock,3,&frequency)==0 && frequency==192000);
    CHECK(CALL(client,10,0ULL)==0);
}
static void send_audio_until(U64 target) {
    U64 position=0, qpc=0;
    CHECK(CALL(clock,4,&position,&qpc)==0);
    while (position*10000000ULL < target*192000ULL && audio_sent<audio_length) {
        BYTE *out=0;
        UINT padding=0;
        CHECK(CALL(client,6,&padding)==0 && padding==0);
        UINT frames=(audio_length-audio_sent)/4;
        if (frames>capacity) frames=capacity;
        CHECK(CALL(renderer,3,frames,&out)==0 && out);
        for (UINT i=0;i<frames*4;++i) out[i]=audio[audio_sent+i];
        CHECK(CALL(renderer,4,frames,0u)==0);
        audio_sent+=frames*4;
        Sleep(10);
        U64 next=0;
        CHECK(CALL(clock,4,&next,&qpc)==0 && next>position);
        position=next;
    }
}

static U64 graphics_device, queue, allocator, root, vertex, srv_heap, sampler_heap, hwnd;
static Object *factory,*chain;
static I64 window_proc(U64 window,UINT id,U64 wp,I64 lp) { return DefWindowProcW(window,id,wp,lp); }
static void start_video(void) {
    static const WindowClass wc={.size=80,.proc=window_proc,.class_name=window_name};
    static const float vertices[3][8] = {
        {-1,-1,0,1,0,1,0,0}, {3,-1,0,1,2,1,0,0}, {-1,3,0,1,0,-1,0,0}
    };
    // Serialized version-1 root signature: one SRV table and one sampler table.
    static const UINT root_payload[]={
        1,2,24,0,104,0,
        0,5,48,0,5,76,
        1,56,0,1,0,0,0,
        1,84,3,1,0,0,0
    };
    Object *chain1=0;
    CHECK(RegisterClassExW(&wc));
    hwnd=CreateWindowExW(0,window_name,window_name,0,0,0,32,32,0,0,0,0);
    CHECK(hwnd);
    CHECK(CreateDXGIFactory2(0,&factory4,&factory)==0);
    CHECK(XenoraCreateDevice(&graphics_device)==0);
    CHECK(XenoraCreateCommandQueue(graphics_device,0,&queue)==0);
    CHECK(XenoraCreateCommandAllocator(graphics_device,0,&allocator)==0);
    CHECK(XenoraCreateBuffer(graphics_device,(U64)vertices,sizeof(vertices),&vertex)==0);
    CHECK(XenoraCreateDescriptorHeap(graphics_device,0,1,&srv_heap)==0);
    CHECK(XenoraCreateDescriptorHeap(graphics_device,1,1,&sampler_heap)==0);
    CHECK(XenoraCreateSampler(graphics_device,sampler_heap,0,0,3,3,3)==0);
    CHECK(XenoraCreateRootSignatureRts0(graphics_device,(U64)root_payload,sizeof(root_payload),&root)==0);
    SwapDesc desc={32,32,28,0,1,0,32,2,0,4,3,0};
    CHECK(CALL(factory,15,queue,hwnd,&desc,0ULL,0ULL,&chain1)==0);
    CHECK(CALL(chain1,0,&swapchain3,&chain)==0);
    CHECK(RELEASE(chain1)==1);
}

static BYTE rgba[32*32*4];
static void present(BYTE *bgra) {
    Object *surface_view=0;
    U64 texture=0,list=0;
    for (UINT i=0;i<sizeof(rgba);i+=4) {
        rgba[i]=bgra[i+2]; rgba[i+1]=bgra[i+1]; rgba[i+2]=bgra[i]; rgba[i+3]=255;
    }
    CHECK(XenoraCreateTexture2D(graphics_device,32,32,28,(U64)rgba,&texture)==0);
    CHECK(XenoraCreateShaderResourceView(graphics_device,srv_heap,0,texture,28)==0);
    UINT index=(UINT)CALL(chain,36,0ULL);
    CHECK(index<2 && CALL(chain,9,index,&surface,&surface_view)==0);
    CHECK(XenoraCreateCommandList(graphics_device,allocator,0,&list)==0);
    CHECK(XenoraSetDescriptorHeaps(list,srv_heap,sampler_heap)==0);
    CHECK(XenoraSetGraphicsRootSignature(list,root)==0);
    CHECK(XenoraSetGraphicsRootDescriptorTable(list,0,srv_heap,0)==0);
    CHECK(XenoraSetGraphicsRootDescriptorTable(list,1,sampler_heap,0)==0);
    CHECK(XenoraSetRenderTarget(list,(U64)surface_view,0xff000000u)==0);
    CHECK(XenoraSetViewport(list,32,32)==0);
    CHECK(XenoraSetVertexBuffer(list,0,vertex,0,32)==0);
    CHECK(XenoraDraw(list,3,1,0)==0);
    CHECK(XenoraCloseCommandList(list)==0);
    CHECK(XenoraExecuteCommandLists(queue,list)==0);
    CHECK(XenoraDestroyCommandList(list)==0);
    CHECK(RELEASE(surface_view)==0);
    CHECK(CALL(chain,8,0u,0u)==0);
    // The descriptor owns a live reference; replacement on the next frame
    // releases it. Six bounded textures live at most for this guest lifetime.
}

static void verify_seek(Object *reader) {
    UINT selected=0, flags=0;
    U64 time=0;
    Object *sample;
    Variant position={20,{0,0,0},1000000ULL,0};
    CHECK(CALL(reader,8,&zero,&position)==0);
    CHECK(CALL(reader,10,ALL)==0);
    CHECK(CALL(reader,4,AUDIO,0u)==0);
    CHECK(CALL(reader,3,AUDIO,&selected)==0 && !selected);
    CHECK(CALL(reader,9,AUDIO,0u,0ULL,&flags,&time,&sample)==MF_E_INVALIDREQUEST);
    sample=read_sample(reader,VIDEO,&time,&flags);
    CHECK(sample && time==1000000ULL);
    CHECK(RELEASE(sample)==0);
    position.value=2000001ULL;
    CHECK(CALL(reader,8,&zero,&position)!=0);
    position.value=0;
    CHECK(CALL(reader,8,&zero,&position)==0);
    CHECK(CALL(reader,4,AUDIO,1u)==0);
}

static void verify_package(void) {
    static const WORD package_path[]={'P',':','\\','e','c','h','o','.','m','p','4',0};
    static const WORD escape[]={'P',':','\\','.','.','\\','o','u','t','s','i','d','e','.','m','p','4',0};
    static const WORD malformed[]={'P',':','\\',0xd800,0};
    static const WORD wrong_drive[]={'D',':','\\','e','c','h','o','.','m','p','4',0};
    static const WORD missing[]={'P',':','\\','m','i','s','s','i','n','g','.','m','p','4',0};
    static const WORD invalid_media[]={'P',':','\\','i','n','v','a','l','i','d','.','m','p','4',0};
    Object *reader=0,*stream=0,*other=0;
    Variant length={0};
    CHECK(MFCreateSourceReaderFromURL(escape,0,&reader)==E_ACCESSDENIED && !reader);
    CHECK(MFCreateSourceReaderFromURL(malformed,0,&reader)==E_INVALIDARG && !reader);
    CHECK(MFCreateSourceReaderFromURL(wrong_drive,0,&reader)==PATH_NOT_FOUND && !reader);
    CHECK(MFCreateSourceReaderFromURL(missing,0,&reader)==FILE_NOT_FOUND && !reader);
    CHECK(MFCreateSourceReaderFromURL(invalid_media,0,&reader)==MF_E_INVALIDMEDIATYPE && !reader);
    CHECK(MFCreateFile(1,0,0,escape,&stream)==E_ACCESSDENIED && !stream);
    CHECK(MFCreateFile(1,0,0,malformed,&stream)==E_INVALIDARG && !stream);
    CHECK(MFCreateFile(1,0,0,missing,&stream)==FILE_NOT_FOUND && !stream);
    CHECK(MFCreateFile(1,0,0,invalid_media,&stream)==0 && stream);
    CHECK(MFCreateSourceReaderFromByteStream(stream,0,&reader)==MF_E_INVALIDMEDIATYPE && !reader);
    CHECK(RELEASE(stream)==0);

    CHECK(MFCreateSourceReaderFromURL(package_path,0,&reader)==0 && reader);
    CHECK(CALL(reader,12,SOURCE,&duration,&length)==0 && length.type==21 && length.value==2000000ULL);
    check_native_types(reader);
    verify_seek(reader);
    CHECK(MFCreateFile(1,0,0,package_path,&stream)==0 && stream);
    verify_byte_stream(stream);
    CHECK(CALL(stream,5,0ULL)==E_ACCESSDENIED);
    CHECK(MFCreateSourceReaderFromByteStream(stream,0,&other)==0 && other);
    check_native_types(other);
    verify_seek(other);
    // Both URL and byte-stream readers expose the first decoded picture.
    UINT flags=0,bytes_a=0,bytes_b=0;
    U64 time=0;
    BYTE *pixels_a=0,*pixels_b=0;
    Object *sample_a=read_sample(reader,VIDEO,&time,&flags);
    CHECK(sample_a && time==0);
    Object *sample_b=read_sample(other,VIDEO,&time,&flags);
    CHECK(sample_b && time==0);
    Object *buffer_a=sample_buffer(sample_a,&pixels_a,&bytes_a);
    Object *buffer_b=sample_buffer(sample_b,&pixels_b,&bytes_b);
    CHECK(bytes_a==32*32*4 && bytes_b==bytes_a);
    for (UINT i=0;i<bytes_a;++i) CHECK(pixels_a[i]==pixels_b[i]);
    unlock_sample(sample_a,buffer_a);
    unlock_sample(sample_b,buffer_b);
    CHECK(RELEASE(other)==0);
    CHECK(RELEASE(stream)==0);
    CHECK(RELEASE(reader)==0);
}

void entry(void) {
    Object *reader=0,*bytes=0,*other=0;
    Variant length={0};
    CHECK(MFStartup(0x00020070u,0)==0);
    CHECK(MFStartup(0x00020070u,1)==0);
    CHECK(MFShutdown()==0);
    if (NEGATIVE_CASE==3) {
        verify_package();
        CHECK(MFShutdown()==0);
        ExitProcess(0);
    }
    stage_media();
    CHECK(MFCreateSourceReaderFromURL(traversal,0,&reader)!=0 && !reader);
    CHECK(MFCreateSourceReaderFromURL(network,0,&reader)!=0 && !reader);
    CHECK(MFCreateSourceReaderFromURL(path,0,0)==E_POINTER);
    CHECK(MFCreateSourceReaderFromURL(path,0,&reader)==0 && reader);
#if NEGATIVE_CASE == 1
    Method stale=reader->vt[3];
    U64 address=(U64)reader;
    CHECK(RELEASE(reader)==0);
    UINT selected=0;
    // A final Release makes the COM identity unusable.
    stale(address,VIDEO,&selected);
    ExitProcess(0);
#elif NEGATIVE_CASE == 2
    CHECK(RELEASE(reader)==0);
    CHECK(MFShutdown()==0);
    CHECK(MFShutdown()==MF_E_PLATFORM_NOT_INITIALIZED);
    ExitProcess(0);
#endif
    verify_objects();
    CHECK(CALL(reader,3,123u,&audio_length)==MF_E_INVALIDSTREAMNUMBER);
    CHECK(CALL(reader,3,VIDEO,0ULL)==E_POINTER);
    CHECK(CALL(reader,12,SOURCE,&duration,&length)==0 && length.type==21 && length.value==2000000ULL);
    check_native_types(reader);
    verify_type_changes(reader);
    CHECK(MFCreateFile(1,0,0,path,&bytes)==0 && bytes);
    verify_byte_stream(bytes);
    CHECK(MFCreateSourceReaderFromByteStream(bytes,0,&other)==0 && other);
    verify_any_stream(other);
    verify_type_constraints(other);
    verify_seek(other);
    CHECK(RELEASE(other)==0);
    RELEASE(bytes);
    verify_seek(reader);
    collect_audio(reader);
    start_video();
    start_audio();
    UINT count=0,flags=0;
    U64 time=0;
    while (count<7) {
        Object *sample=read_sample(reader,VIDEO,&time,&flags);
        if (!sample) break;
        CHECK(time==(U64)count*10000000ULL/30);
        send_audio_until(time);
        BYTE *data=0;
        UINT size=0;
        Object *buffer=sample_buffer(sample,&data,&size);
        CHECK(size==sizeof(rgba));
        present(data);
        unlock_sample(sample,buffer);
        ++count;
    }
    CHECK(count==6 && flags & EOS);
    send_audio_until(3000000ULL);
    CHECK(audio_sent==audio_length);
    CHECK(CALL(client,11,0ULL)==0);
    RELEASE(clock); RELEASE(renderer); RELEASE(client); RELEASE(device); RELEASE(enumerator);
    CoUninitialize();
    CHECK(RELEASE(chain)==0);
    RELEASE(factory);
    CHECK(DestroyWindow(hwnd));
    CHECK(XenoraDestroyCommandQueue(queue)==0);
    CHECK(RELEASE(reader)==0);
    CHECK(MFShutdown()==0);
    ExitProcess(0);
}
