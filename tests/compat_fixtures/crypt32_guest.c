// SPDX-License-Identifier: GPL-3.0-or-later
//
// Original freestanding guest witness for the local crypt32.dll subset:
// string conversion round trips, session DPAPI protection, in-place memory
// protection and the in-memory certificate store. Exits with a distinct
// nonzero status identifying the first failed check, zero on success.

typedef unsigned long long UINT64;
typedef unsigned long DWORD;
typedef unsigned short WCHAR;
typedef int BOOL;
typedef void *LPVOID;

typedef struct {
    DWORD cbData;
    unsigned char *pbData;
} DATA_BLOB;

typedef struct {
    DWORD dwCertEncodingType;
    unsigned char *pbCertEncoded;
    DWORD cbCertEncoded;
    LPVOID pCertInfo;
    UINT64 hCertStore;
} CERT_CONTEXT;

__declspec(dllimport) BOOL __stdcall CryptBinaryToStringW(
    const unsigned char *pbBinary, DWORD cbBinary, DWORD dwFlags,
    WCHAR *pszString, DWORD *pcchString);
__declspec(dllimport) BOOL __stdcall CryptStringToBinaryW(
    const WCHAR *pszString, DWORD cchString, DWORD dwFlags,
    unsigned char *pbBinary, DWORD *pcbBinary, DWORD *pdwSkip, DWORD *pdwFlags);
__declspec(dllimport) BOOL __stdcall CryptBinaryToStringA(
    const unsigned char *pbBinary, DWORD cbBinary, DWORD dwFlags,
    char *pszString, DWORD *pcchString);
__declspec(dllimport) BOOL __stdcall CryptStringToBinaryA(
    const char *pszString, DWORD cchString, DWORD dwFlags,
    unsigned char *pbBinary, DWORD *pcbBinary, DWORD *pdwSkip, DWORD *pdwFlags);
__declspec(dllimport) BOOL __stdcall CryptProtectData(
    DATA_BLOB *pDataIn, const WCHAR *szDataDescr, DATA_BLOB *pOptionalEntropy,
    LPVOID pvReserved, LPVOID pPromptStruct, DWORD dwFlags, DATA_BLOB *pDataOut);
__declspec(dllimport) BOOL __stdcall CryptUnprotectData(
    DATA_BLOB *pDataIn, WCHAR **ppszDataDescr, DATA_BLOB *pOptionalEntropy,
    LPVOID pvReserved, LPVOID pPromptStruct, DWORD dwFlags, DATA_BLOB *pDataOut);
__declspec(dllimport) BOOL __stdcall CryptProtectMemory(
    LPVOID pData, DWORD cbData, DWORD dwFlags);
__declspec(dllimport) BOOL __stdcall CryptUnprotectMemory(
    LPVOID pData, DWORD cbData, DWORD dwFlags);
__declspec(dllimport) UINT64 __stdcall CertOpenStore(
    const char *lpszStoreProvider, DWORD dwEncodingType, UINT64 hCryptProv,
    DWORD dwFlags, const void *pvPara);
__declspec(dllimport) BOOL __stdcall CertCloseStore(UINT64 hCertStore, DWORD dwFlags);
__declspec(dllimport) BOOL __stdcall CertAddEncodedCertificateToStore(
    UINT64 hCertStore, DWORD dwCertEncodingType, const unsigned char *pbCertEncoded,
    DWORD cbCertEncoded, DWORD dwAddDisposition, CERT_CONTEXT **ppCertContext);
__declspec(dllimport) CERT_CONTEXT *__stdcall CertEnumCertificatesInStore(
    UINT64 hCertStore, CERT_CONTEXT *pPrevCertContext);
__declspec(dllimport) CERT_CONTEXT *__stdcall CertFindCertificateInStore(
    UINT64 hCertStore, DWORD dwCertEncodingType, DWORD dwFindFlags, DWORD dwFindType,
    const void *pvFindPara, CERT_CONTEXT *pPrevCertContext);
__declspec(dllimport) CERT_CONTEXT *__stdcall CertDuplicateCertificateContext(
    CERT_CONTEXT *pCertContext);
__declspec(dllimport) BOOL __stdcall CertFreeCertificateContext(CERT_CONTEXT *pCertContext);
__declspec(dllimport) void __stdcall ExitProcess(unsigned int code);
__declspec(dllimport) DWORD __stdcall GetLastError(void);
__declspec(dllimport) LPVOID __stdcall LocalFree(LPVOID memory);

#define CRYPT_STRING_BASE64HEADER 0
#define CRYPT_STRING_BASE64 1
#define CRYPT_STRING_HEXASCII 5
#define CRYPT_STRING_HEXRAW 0xc
#define CERT_STORE_ADD_ALWAYS 4
#define CERT_CLOSE_STORE_CHECK_FLAG 2
#define CERT_FIND_ANY 0
#define CERT_FIND_SHA1_HASH 0x10000
#define X509_ASN_ENCODING 1
#define PKCS_7_ASN_ENCODING 2
#define ERROR_MORE_DATA 234
#define ERROR_INVALID_USER_BUFFER 1784
#define CRYPT_E_PENDING_CLOSE 0x8009200Fu

static void die(unsigned int code) { ExitProcess(code); }

static int bytes_equal(const unsigned char *a, const unsigned char *b, DWORD len) {
    for (DWORD i = 0; i < len; i++)
        if (a[i] != b[i])
            return 0;
    return 1;
}

static int wide_equal(const WCHAR *a, const WCHAR *b) {
    DWORD i = 0;
    for (;;) {
        if (a[i] != b[i])
            return 0;
        if (!a[i])
            return 1;
        i++;
    }
}

static DWORD wide_len(const WCHAR *a) {
    DWORD len = 0;
    while (a[len])
        len++;
    return len;
}

static int wide_contains(const WCHAR *haystack, const WCHAR *needle) {
    DWORD nlen = wide_len(needle);
    DWORD hlen = wide_len(haystack);
    if (nlen > hlen)
        return 0;
    for (DWORD start = 0; start + nlen <= hlen; start++) {
        DWORD i = 0;
        while (i < nlen && haystack[start + i] == needle[i])
            i++;
        if (i == nlen)
            return 1;
    }
    return 0;
}

static const WCHAR *wz(const char *ascii) {
    static WCHAR buffer[256];
    DWORD i = 0;
    while (ascii[i] && i < 255) {
        buffer[i] = (WCHAR)(unsigned char)ascii[i];
        i++;
    }
    buffer[i] = 0;
    return buffer;
}

__declspec(noinline) static void test_strings(void) {
    static const unsigned char foobar[6] = {'f', 'o', 'o', 'b', 'a', 'r'};
    WCHAR wide[256];
    unsigned char binary[256];
    DWORD chars, count, skip, flags;

    // RFC 4648 base64 vector, two-pass probing.
    chars = 0;
    if (!CryptBinaryToStringW(foobar, 6, CRYPT_STRING_BASE64, 0, &chars))
        die(10);
    if (chars != 11)
        die(11); // 8 base64 chars + CRLF + NUL
    chars = 4;
    if (CryptBinaryToStringW(foobar, 6, CRYPT_STRING_BASE64, wide, &chars))
        die(12);
    if (GetLastError() != ERROR_MORE_DATA)
        die(13);
    if (chars != 11)
        die(14);
    chars = 256;
    if (!CryptBinaryToStringW(foobar, 6, CRYPT_STRING_BASE64, wide, &chars))
        die(15);
    if (chars != 10)
        die(16); // excludes the terminator on success
    if (!wide_equal(wide, wz("Zm9vYmFy\r\n")))
        die(17);

    count = 0;
    if (!CryptStringToBinaryW(wide, 0, CRYPT_STRING_BASE64, 0, &count, &skip, &flags))
        die(18);
    if (count != 6)
        die(19);
    count = 256;
    skip = 99;
    flags = 99;
    if (!CryptStringToBinaryW(wide, 0, CRYPT_STRING_BASE64, binary, &count, &skip, &flags))
        die(20);
    if (count != 6 || !bytes_equal(binary, foobar, 6))
        die(21);
    if (skip != 0 || flags != CRYPT_STRING_BASE64)
        die(22);

    // Base64 with certificate headers round trips.
    chars = 256;
    if (!CryptBinaryToStringW(foobar, 6, CRYPT_STRING_BASE64HEADER, wide, &chars))
        die(23);
    if (!wide_contains(wide, wz("-----BEGIN CERTIFICATE-----")))
        die(24);
    if (!wide_contains(wide, wz("Zm9vYmFy")))
        die(25);
    count = 256;
    if (!CryptStringToBinaryW(wide, 0, CRYPT_STRING_BASE64HEADER, binary, &count, 0, 0))
        die(26);
    if (count != 6 || !bytes_equal(binary, foobar, 6))
        die(27);

    // Raw hex round trip.
    chars = 256;
    if (!CryptBinaryToStringW(foobar, 6, CRYPT_STRING_HEXRAW, wide, &chars))
        die(28);
    if (!wide_equal(wide, wz("666F6F626172\r\n")))
        die(29);
    count = 256;
    if (!CryptStringToBinaryW(wide, 0, CRYPT_STRING_HEXRAW, binary, &count, 0, 0))
        die(30);
    if (count != 6 || !bytes_equal(binary, foobar, 6))
        die(31);

    // Hex+ASCII dump round trip.
    chars = 256;
    if (!CryptBinaryToStringW(foobar, 6, CRYPT_STRING_HEXASCII, wide, &chars))
        die(32);
    count = 256;
    if (!CryptStringToBinaryW(wide, 0, CRYPT_STRING_HEXASCII, binary, &count, 0, 0))
        die(33);
    if (count != 6 || !bytes_equal(binary, foobar, 6))
        die(34);

    // ANSI variants agree with the wide ones.
    char ansi[256];
    chars = 256;
    if (!CryptBinaryToStringA(foobar, 6, CRYPT_STRING_BASE64, ansi, &chars))
        die(35);
    if (ansi[0] != 'Z' || ansi[1] != 'm' || ansi[9] != '\n')
        die(36);
    count = 256;
    if (!CryptStringToBinaryA(ansi, 0, CRYPT_STRING_BASE64, binary, &count, 0, 0))
        die(37);
    if (count != 6 || !bytes_equal(binary, foobar, 6))
        die(38);

    // Malformed base64 fails cleanly.
    WCHAR bad[2] = {(WCHAR)'A', 0};
    count = 256;
    if (CryptStringToBinaryW(bad, 0, CRYPT_STRING_BASE64, binary, &count, 0, 0))
        die(39);
}

__declspec(noinline) static void test_dpapi(void) {
    static const unsigned char secret_bytes[32] = {
        0x10, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00,
        0x01, 0x12, 0x23, 0x34, 0x45, 0x56, 0x67, 0x78,
        0x89, 0x9a, 0xab, 0xbc, 0xcd, 0xde, 0xef, 0xf0,
    };
    static unsigned char entropy_bytes[7] = {'e', 'n', 't', 'r', 'o', 'p', 'y'};
    DATA_BLOB input, entropy, output, verify;
    input.cbData = 32;
    input.pbData = (unsigned char *)secret_bytes;
    entropy.cbData = 7;
    entropy.pbData = entropy_bytes;
    output.cbData = 0;
    output.pbData = 0;
    WCHAR descr_text[11] = {'t','e','s','t','-','d','e','s','c','r',0};

    // Null input blob pointer is rejected.
    if (CryptProtectData(0, descr_text, &entropy, 0, 0, 1, &output))
        die(40);

    if (!CryptProtectData(&input, descr_text, &entropy, 0, 0, 1, &output))
        die(41);
    if (output.cbData <= 32 || output.pbData == 0)
        die(42);

    // A blob that points at unmapped memory fails cleanly instead of faulting.
    DATA_BLOB wild;
    wild.cbData = 16;
    wild.pbData = (unsigned char *)(UINT64)0x10;
    DATA_BLOB scratch;
    if (CryptUnprotectData(&wild, 0, &entropy, 0, 0, 1, &scratch))
        die(43);

    // Correct entropy decrypts with the description preserved.
    WCHAR *returned_descr = 0;
    verify.cbData = 0;
    verify.pbData = 0;
    if (!CryptUnprotectData(&output, &returned_descr, &entropy, 0, 0, 1, &verify))
        die(44);
    if (verify.cbData != 32 || !bytes_equal(verify.pbData, secret_bytes, 32))
        die(45);
    if (returned_descr == 0 || !wide_equal(returned_descr, descr_text))
        die(46);

    // Corrupting one ciphertext byte in a copy is detected.
    static unsigned char corrupted[1024];
    if (output.cbData > sizeof(corrupted))
        die(47);
    for (DWORD i = 0; i < output.cbData; i++)
        corrupted[i] = output.pbData[i];
    corrupted[output.cbData - 17] ^= 0x01;
    DATA_BLOB tampered;
    tampered.cbData = output.cbData;
    tampered.pbData = corrupted;
    DATA_BLOB scratch2;
    if (CryptUnprotectData(&tampered, 0, &entropy, 0, 0, 1, &scratch2))
        die(48);

    // Wrong entropy is rejected as well.
    entropy_bytes[0] = 'E';
    if (CryptUnprotectData(&output, 0, &entropy, 0, 0, 1, &scratch2))
        die(49);
    entropy_bytes[0] = 'e';

    LocalFree(verify.pbData);
    LocalFree(returned_descr);
    LocalFree(output.pbData);
}

__declspec(noinline) static void test_memory_protection(void) {
    static unsigned char block[48];
    static unsigned char original[48];
    for (DWORD i = 0; i < 48; i++)
        block[i] = original[i] = (unsigned char)(i * 7 + 3);

    // Lengths must be exact multiples of the 16-byte block size.
    if (CryptProtectMemory(block, 20, 0))
        die(50);
    if (GetLastError() != ERROR_INVALID_USER_BUFFER)
        die(51);

    if (!CryptProtectMemory(block, 48, 0))
        die(52);
    if (bytes_equal(block, original, 48))
        die(53);
    if (!CryptUnprotectMemory(block, 48, 0))
        die(54);
    if (!bytes_equal(block, original, 48))
        die(55);
}

__declspec(noinline) static void test_cert_store(void) {
    // Synthetic DER-shaped certificate: SEQUENCE with definite length
    // covering the whole input. No X.509 semantics are implied.
    static const unsigned char der[13] = {
        0x30, 0x0b, 0x02, 0x01, 0x01, 0x05, 0x00, 0x04, 0x04, 0xaa, 0xbb, 0xcc, 0xdd,
    };
    static unsigned char sha1[20] = {
        0x5b, 0x3e, 0xe2, 0xa8, 0xb5, 0xba, 0x5a, 0x36, 0x4e, 0x7f,
        0x54, 0xb5, 0xb6, 0x5c, 0x99, 0x48, 0x0f, 0x7d, 0x93, 0xce,
    };
    UINT64 store = CertOpenStore((const char *)(UINT64)2, X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, 0, 0, 0);
    if (store == 0)
        die(60);

    CERT_CONTEXT *added = 0;
    if (!CertAddEncodedCertificateToStore(store, X509_ASN_ENCODING, der, 13, CERT_STORE_ADD_ALWAYS, &added))
        die(61);
    if (added == 0)
        die(62);
    if ((added->dwCertEncodingType & X509_ASN_ENCODING) == 0)
        die(63);
    if (added->cbCertEncoded != 13 || !bytes_equal(added->pbCertEncoded, der, 13))
        die(64);
    if (added->hCertStore != store)
        die(65);

    // Enumeration consumes the previous context, so single-certificate
    // enumeration yields exactly one context then null.
    CERT_CONTEXT *first = CertEnumCertificatesInStore(store, 0);
    if (first == 0)
        die(66);
    if (CertEnumCertificatesInStore(store, first) != 0)
        die(67);

    // CERT_FIND_ANY and SHA-1 hash lookup locate the certificate.
    CERT_CONTEXT *any = CertFindCertificateInStore(store, X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, 0, CERT_FIND_ANY, 0, 0);
    if (any == 0)
        die(68);
    if (!bytes_equal(any->pbCertEncoded, der, 13))
        die(69);
    DATA_BLOB hash;
    hash.cbData = 20;
    hash.pbData = sha1;
    CERT_CONTEXT *by_hash = CertFindCertificateInStore(store, X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, 0, CERT_FIND_SHA1_HASH, &hash, 0);
    if (by_hash == 0)
        die(70);
    sha1[0] ^= 0xff;
    if (CertFindCertificateInStore(store, X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, 0, CERT_FIND_SHA1_HASH, &hash, 0) != 0)
        die(71);
    sha1[0] ^= 0xff;

    // Duplication returns the same pointer and raises the reference count.
    if (CertDuplicateCertificateContext(added) != added)
        die(72);

    // Closing with the check flag while contexts are live reports the
    // documented pending-close error, and the store is closed regardless.
    if (CertCloseStore(store, CERT_CLOSE_STORE_CHECK_FLAG))
        die(73);
    if (GetLastError() != CRYPT_E_PENDING_CLOSE)
        die(74);

    // Context copies stay valid after the store is gone and are freed
    // independently.
    CertFreeCertificateContext(by_hash);
    CertFreeCertificateContext(any);
    CertFreeCertificateContext(added);
    CertFreeCertificateContext(added);

    // A fresh store with no live contexts closes cleanly under the check flag.
    UINT64 second = CertOpenStore((const char *)(UINT64)2, X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, 0, 0, 0);
    if (second == 0)
        die(75);
    if (!CertCloseStore(second, CERT_CLOSE_STORE_CHECK_FLAG))
        die(76);
}

void entry(void) {
    test_strings();
    test_dpapi();
    test_memory_protection();
    test_cert_store();
    ExitProcess(0);
}
