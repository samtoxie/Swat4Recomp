/* Runs identically under Wine and the recompiler; stdout must match byte for byte.
 * Exercises the game's own msvcr71.dll and Core.dll. Built without a CRT. */
#include <windows.h>
typedef unsigned long long u64;
#define CRT(ret, name, args) static ret (__cdecl *p_##name) args;
CRT(int, printf, (const char *, ...))
CRT(int, sprintf, (char *, const char *, ...))
CRT(int, sscanf, (const char *, const char *, ...))
CRT(double, strtod, (const char *, char **))
CRT(long, strtol, (const char *, char **, int))
CRT(void, qsort, (void *, size_t, size_t, int (__cdecl *)(const void *, const void *)))
CRT(void *, malloc, (size_t))
CRT(void *, realloc, (void *, size_t))
CRT(void, free, (void *))
CRT(void *, memmove, (void *, const void *, size_t))
CRT(void *, memset, (void *, int, size_t))
CRT(int, memcmp, (const void *, const void *, size_t))
CRT(char *, strstr, (const char *, const char *))
CRT(size_t, strcspn, (const char *, const char *)) CRT(size_t, strspn, (const char *, const char *)) CRT(char *, strpbrk, (const char *, const char *))
CRT(int, toupper, (int))
CRT(int, isalpha, (int))
CRT(int, rand, (void))
CRT(void, srand, (unsigned))
/* A real import: the recompiler finds longjmp resume points from the import table. */
__declspec(dllimport) int __cdecl _setjmp3(int *, int, ...) __attribute__((returns_twice));
CRT(void, longjmp, (int *, int))
CRT(int, fflush, (void *))
CRT(double, sin, (double)) CRT(double, cos, (double)) CRT(double, tan, (double)) CRT(double, atan2, (double, double))
CRT(double, exp, (double)) CRT(double, log, (double)) CRT(double, pow, (double, double)) CRT(double, sqrt, (double))
CRT(double, fmod, (double, double)) CRT(double, floor, (double)) CRT(double, ceil, (double)) CRT(double, atan, (double))
CRT(void, exit, (int))
static HMODULE crt, core;
static void *need(HMODULE m, const char *n) {
    void *p = (void *)GetProcAddress(m, n);
    if (!p) { DWORD k; WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), n, lstrlenA(n), &k, 0); ExitProcess(3); }
    return p;
}
static unsigned seed = 12345;
static unsigned rnd(void) { seed = seed * 1664525u + 1013904223u; return seed ^ seed >> 15; }
static u64 bits(double d) { union { double d; u64 u; } x; x.d = d; return x.u; }
static int __cdecl cmp(const void *a, const void *b) { int x = *(const int *)a, y = *(const int *)b; return x < y ? -1 : x > y; }

/* Every ALU op with its flags, straight from the hardware definition. */
#define OP2(ins) { unsigned r = a, f; __asm__ volatile(ins " %2,%0\n pushfl\n popl %1" : "+r"(r), "=r"(f) : "r"(b) : "cc"); acc = acc * 31 + r; acc = acc * 31 + (f & 0x8c5); }
#define SH(ins, sz, mask) { unsigned r = a, f; __asm__ volatile("xorl %%eax,%%eax\n" ins " %%cl,%" sz "0\n pushfl\n popl %1" : "+q"(r), "=r"(f) : "c"(b) : "cc", "eax"); acc = acc * 31 + r; acc = acc * 31 + (f & (mask)); }
/* Bit strings in memory: a register index reaches beyond the operand, in both directions. */
#define BIT(ins, T, c) { T n = (T)((int)(rnd() % 512) - 256); unsigned char f; __asm__ volatile(ins " %2,%1\n setc %0" : "=q"(f), "+m"(*(T *)(m + 32)) : c(n) : "cc", "memory"); acc = acc * 31 + f; }
static void bitstrings(void) {
    static unsigned char m[72]; unsigned acc = 0; int k;
    for (k = 0; k < 72; k++) m[k] = (unsigned char)rnd();
    for (k = 0; k < 5000; k++) {
        BIT("btl", int, "r") BIT("btsl", int, "r") BIT("btrl", int, "r") BIT("btcl", int, "r")
        BIT("btw", short, "r") BIT("btsw", short, "r") BIT("btrw", short, "r") BIT("btcw", short, "r")
    }
    for (k = 0; k < 72; k++) acc = acc * 31 + m[k];
    p_printf("bit strings %08x\n", acc);
    p_printf("spans %d %d %d %s\n", (int)p_strcspn("map name\\key", "\\/"), (int)p_strcspn("none", "xyz"), (int)p_strspn("aabbcd", "ab"), p_strpbrk("host:port", ":;"));
}
static void alu(void) {
    unsigned acc = 0; int k;
    for (k = 0; k < 20000; k++) {
        unsigned a = rnd(), b = rnd();
        if (k % 7 == 0) a = 0x80000000u; if (k % 11 == 0) b = 0; if (k % 13 == 0) b = a; if (k % 17 == 0) a = 0xffffffffu;
        OP2("addl") OP2("subl") OP2("andl") OP2("orl") OP2("xorl") OP2("cmpl")
        OP2("stc\n adcl") OP2("clc\n adcl") OP2("stc\n sbbl") OP2("clc\n sbbl")
        { unsigned r = a, f; __asm__ volatile("addb %b2,%b0\n pushfl\n popl %1" : "+q"(r), "=r"(f) : "q"(b) : "cc"); acc = acc * 31 + r + (f & 0x8c5); }
        { unsigned r = a, f; __asm__ volatile("subw %w2,%w0\n pushfl\n popl %1" : "+q"(r), "=r"(f) : "q"(b) : "cc"); acc = acc * 31 + r + (f & 0x8c5); }
        { unsigned r = a, f; __asm__ volatile("stc\n incl %0\n negl %0\n decl %0\n pushfl\n popl %1" : "+r"(r), "=r"(f) : : "cc"); acc = acc * 31 + r + (f & 0x8c5); }
        { unsigned lo, hi, f; __asm__ volatile("mull %4\n pushfl\n popl %2" : "=a"(lo), "=d"(hi), "=&r"(f) : "0"(a), "r"(b) : "cc"); acc = acc * 31 + lo + hi * 7 + (f & 0x801); }
        { unsigned lo, hi, f; __asm__ volatile("imull %4\n pushfl\n popl %2" : "=a"(lo), "=d"(hi), "=&r"(f) : "0"(a), "r"(b) : "cc"); acc = acc * 31 + lo + hi * 7 + (f & 0x801); }
        if (b) { unsigned q, r; __asm__ volatile("divl %4" : "=a"(q), "=d"(r) : "0"(a), "1"(a % b), "r"(b) : "cc"); acc = acc * 31 + q + r * 7; }
        if (b && b != 0xffffffffu) { int q, r; __asm__ volatile("cltd\n idivl %3" : "=a"(q), "=&d"(r) : "0"(a), "r"(b) : "cc"); acc = acc * 31 + q + r * 7; }
        SH("shll", "", (b & 31) == 1 ? 0x8c5 : (b & 31) ? 0xc5 : 0) SH("shrl", "", (b & 31) == 1 ? 0x8c5 : (b & 31) ? 0xc5 : 0)
        SH("sarl", "", (b & 31) == 1 ? 0x8c5 : (b & 31) ? 0xc5 : 0) SH("roll", "", (b & 31) ? 1 : 0) SH("rorl", "", (b & 31) ? 1 : 0)
        { unsigned r = a; __asm__ volatile("shldl %%cl,%2,%0" : "+r"(r) : "c"(b), "r"(k * 77777) : "cc"); acc = acc * 31 + r; }
        { unsigned r = a; __asm__ volatile("shrdl %%cl,%2,%0" : "+r"(r) : "c"(b), "r"(k * 77777) : "cc"); acc = acc * 31 + r; }
        { unsigned r = a; __asm__ volatile("shrl $1,%1\n rcrl $1,%0" : "+r"(r), "+r"(b) : : "cc"); acc = acc * 31 + r; }
        { int j; static const char *names = ""; (void)names;
          j = (int)a < (int)b; j = j * 2 + ((int)a <= (int)b); j = j * 2 + (a < b); j = j * 2 + (a <= b); acc = acc * 31 + j; }
        if (k % 4000 == 3999) p_printf("alu %d %08x\n", k, acc);
    }
}
static int classify(int n) {
    switch (n) { case 0: return 11; case 1: return 7; case 2: return 5; case 3: return 99; case 4: return -4; case 5: return 1234; case 6: return 0; case 7: return 3; default: return -1; }
}
static u64 fact(int n) { return n < 2 ? 1 : n * fact(n - 1); }

static void crtests(void) {
    static const double v[] = { 0, 1, -1, 0.5, 3.14159265358979, -2.75, 1e10, 1e-10, 123456.789, 0.1, 100, -0.3, 7.5, 1e300, 2.5, 1e-300 };
    static const char *nums[] = { "0", "1.5", "-2.25e10", "3.1415926535897932", "1e308", "1e-320", "0.1", "123abc", "  42", "-0" };
    char buf[600]; int i, j, a[500]; char *e; double sc = 0;
    for (i = 0; i < 16; i++) p_printf("fmt %d %x %5d|%-8d|%08.3f %g %e %.17g %s %c\n", i * 7919, i * 65537, i, -i, v[i] > 1e20 ? 0 : v[i], v[i], v[i], v[i], "str", 'A' + i);
    for (i = 0; i < 10; i++) { double d = p_strtod(nums[i], &e); p_printf("strtod %016I64x %d\n", bits(d), (int)(e - nums[i])); }
    p_printf("strtol %ld %ld %ld\n", p_strtol("-123", 0, 10), p_strtol("ff", 0, 16), p_strtol("0777", 0, 0));
    p_printf("sscanf %d", p_sscanf("10 20.5 hello", "%d %lf %s", &i, &sc, buf)); p_printf(" %d %g %s\n", i, sc, buf);
    for (i = 0; i < 500; i++) a[i] = rnd() % 10000;
    p_qsort(a, 500, 4, cmp);
    for (i = 0, j = 0; i < 500; i++) { j = j * 31 + a[i]; if (i && a[i - 1] > a[i]) p_printf("UNSORTED\n"); }
    p_printf("qsort %08x\n", j);
    for (i = 0; i < 300; i++) {  /* overlapping moves at every alignment, both directions */
        int s = rnd() % 60, d = rnd() % 60, n = rnd() % 200, k;
        for (k = 0; k < 300; k++) buf[k] = (char)(k * 7 + i);
        p_memmove(buf + d, buf + s, n);
        for (k = 0; k < 300; k++) j = j * 31 + buf[k];
    }
    p_printf("memmove %08x\n", j);
    p_memset(buf, 0x5a, 77); p_printf("memcmp %d %d\n", p_memcmp("abcd", "abce", 4), p_memcmp(buf, buf + 1, 70));
    p_printf("strstr %s\n", p_strstr("the quick brown fox", "brown"));
    for (i = 0, j = 0; i < 256; i++) j = j * 31 + p_toupper(i) + (p_isalpha(i) ? 1 : 0);
    p_printf("ctype %08x\n", j);
    p_srand(42); for (i = 0; i < 5; i++) p_printf("rand %d\n", p_rand());
    { char *p = p_malloc(10); p_memset(p, 'x', 9); p[9] = 0; p = p_realloc(p, 100000); p_printf("realloc %s\n", p); p_free(p); }
    for (i = -1; i < 10; i++) p_printf("switch %d\n", classify(i));
    p_printf("fact %I64u %I64d\n", fact(20), -(long long)fact(20) / 1000003);
}
static void math(void) {
    int i;
    for (i = 0; i < 400; i++) {
        double x = ((int)rnd()) / 65536.0 / (i % 5 * 100 + 1), y = ((int)rnd()) / 1e8 + 0.001;
        float f = (float)x, g = (float)y; int c = (int)x; long long l = (long long)(x * 1e6);
        p_printf("math %016I64x %016I64x %016I64x %d %I64d %d%d%d", bits(p_sqrt(x * x + 1)), bits((double)(f * g + f / g - 1.0f)), bits(p_floor(x) + p_ceil(y)), c, l, x < y, x == y, x > y);
        /* transcendentals: x87 has 64-bit mantissas, the recompiler 53; compare 11 digits */
        p_printf(" %.10e %.10e %.10e %.10e %.10e %.10e %.10e\n", p_sin(x), p_cos(x), p_atan2(x, y), p_exp(y), p_log(x * x + 0.5), p_pow(x * x + 0.5, y / 8), p_fmod(x, y));
    }
}
static int jb[16];
static void jump(int n) { if (n == 0) p_longjmp(jb, 5); jump(n - 1); p_printf("not reached\n"); }
static void exceptions(void) {
    int v = _setjmp3(jb, 0);
    p_printf("setjmp %d\n", v);
    if (v == 0) jump(6);
}
static void corelib(void) {
    static const char *names[] = { "?appAtoi@@YAHPBG@Z", "?appStricmp@@YAHPBG0@Z", "?appStrCrc@@YAKPBG@Z", "?appStrCrcCaps@@YAKPBG@Z", "?appCeilLogTwo@@YAEK@Z", "?appMemCrc@@YAKPBXHK@Z" };
    int i; void *p[6];
    for (i = 0; i < 6; i++) { p[i] = (void *)GetProcAddress(core, names[i]); p_printf("core export %d %s\n", i, p[i] ? "yes" : "no"); }
    if (p[0]) p_printf("appAtoi %d\n", ((int (__cdecl *)(const WCHAR *))p[0])(L"-31337"));
    if (p[1]) p_printf("appStricmp %d %d\n", ((int (__cdecl *)(const WCHAR *, const WCHAR *))p[1])(L"SWAT", L"swat"), ((int (__cdecl *)(const WCHAR *, const WCHAR *))p[1])(L"a", L"b"));
    if (p[4]) for (i = 0; i < 20; i++) p_printf("log2 %d\n", ((BYTE (__cdecl *)(DWORD))p[4])(1u << i | i));
}
/* A function with "try { throw 42; } catch (int e)" laid out exactly as MSVC 7.1 does,
 * plus an unwind action standing in for a local's destructor. */
__declspec(dllimport) void __stdcall _CxxThrowException(void *, void *);
extern int __cdecl cxx_try(int value);
extern int throw_info[];
int __cdecl cxx_deep(int depth, int v) {
    volatile int pad[8]; pad[depth & 7] = v;
    if (depth) return cxx_deep(depth - 1, v) + pad[depth & 7];
    if (v) { int x = v; _CxxThrowException(&x, throw_info); }
    return 7;
}
/* Nested calls of cxx_try, whose catch blocks can throw again. */
static int nest, rethrow;
int __cdecl cxx_body(int depth, int v) { if (nest) { nest--; return cxx_try(v); } return cxx_deep(depth, v); }
void __cdecl cxx_caught(int v) { p_printf("caught %d\n", v); if (rethrow) { rethrow--; cxx_deep(2, v + 1); } }
int __cdecl cxx_dtor(void) { p_printf("destructor ran\n"); return 0; }
__asm__(
"    .text\n"
"_cxx_try:\n push %ebp\n mov %esp,%ebp\n push $-1\n push $cxx_handler\n push %fs:0\n mov %esp,%fs:0\n"
"    sub $12,%esp\n push %ebx\n push %esi\n push %edi\n mov %esp,-16(%ebp)\n"   /* [ebp-10h] = esp for the catch */
"    movl $1,-4(%ebp)\n push 8(%ebp)\n push $5\n call _cxx_body\n add $8,%esp\n movl $-1,-4(%ebp)\n"
"cxx_out:\n mov -12(%ebp),%ecx\n mov %ecx,%fs:0\n pop %edi\n pop %esi\n pop %ebx\n mov %ebp,%esp\n pop %ebp\n ret\n"
"cxx_catch:\n push -20(%ebp)\n call _cxx_caught\n add $4,%esp\n mov -20(%ebp),%eax\n mov %eax,-24(%ebp)\n mov $cxx_resume,%eax\n ret\n"
"cxx_resume:\n movl $-1,-4(%ebp)\n mov -24(%ebp),%eax\n add $1000,%eax\n jmp cxx_out\n"
"cxx_handler:\n mov $cxx_funcinfo,%eax\n jmp *__imp____CxxFrameHandler\n"
"    .data\n .align 4\n"
"cxx_int:\n .long 0,0\n .asciz \".H\"\n .align 4\n"
"cxx_ct:\n .long 1,cxx_int,0,-1,0,4,0\n cxx_cta:\n .long 1,cxx_ct\n"
"_throw_info:\n .long 0,0,0,cxx_cta\n"
"cxx_unwind:\n .long -1,0, 0,_cxx_dtor, -1,0\n"      /* state 1 -> 0 runs the "destructor" */
"cxx_catches:\n .long 0,cxx_int,-20,cxx_catch\n"
"cxx_tries:\n .long 0,1,2,1,cxx_catches\n"
"cxx_funcinfo:\n .long 0x19930520,3,cxx_unwind,1,cxx_tries,0,0\n .text\n");

/* Raw SEH: first a handler that continues execution, then one that unwinds. */
static int seen, unwinding;
static EXCEPTION_DISPOSITION __cdecl on_raise(EXCEPTION_RECORD *r, void *frame, CONTEXT *x, void *d) {
    if (r->ExceptionFlags & 2) { unwinding++; return ExceptionContinueSearch; }
    seen = r->ExceptionCode ^ (int)r->NumberParameters ^ (int)r->ExceptionInformation[1];
    return r->ExceptionCode == 0xE0000001 ? ExceptionContinueExecution : ExceptionContinueSearch;
}
static void seh(void) {
    DWORD frame[2]; ULONG_PTR args[2] = { 5, 0x1234 }; int i;
    __asm__ volatile("movl %%fs:0,%0" : "=r"(frame[0]));
    frame[1] = (DWORD)on_raise;
    __asm__ volatile("movl %0,%%fs:0" : : "r"(frame) : "memory");
    RaiseException(0xE0000001, 0, 2, args);
    p_printf("seh continued %x\n", seen);
    for (i = 0; i < 3; i++) p_printf("c++ %d\n", cxx_try(i * 21));
    for (i = 1; i < 5; i++) { nest = i; rethrow = i - (i == 3); p_printf("rethrown %d\n", cxx_try(i * 10)); }
    p_printf("unwind calls %d\n", unwinding);
    __asm__ volatile("movl %0,%%fs:0" : : "r"(frame[0]) : "memory");
}

static CRITICAL_SECTION cs; static HANDLE ev, sem; static volatile LONG total;
static DWORD WINAPI worker(void *p) {
    int i; WaitForSingleObject(ev, INFINITE);
    for (i = 0; i < 20000; i++) { EnterCriticalSection(&cs); total += (int)p; LeaveCriticalSection(&cs); }
    if ((int)p == 3) ExitThread(33);
    ReleaseSemaphore(sem, 1, 0);
    return (int)p * 100;
}
static void threads(void) {
    HANDLE t[4]; int i; DWORD code, id; float f = cxx_try(0);
    InitializeCriticalSection(&cs); ev = CreateEventW(0, TRUE, FALSE, 0); sem = CreateSemaphoreW(0, 0, 10, 0);
    for (i = 0; i < 4; i++) t[i] = CreateThread(0, 0, worker, (void *)(i + 1), i == 2 ? CREATE_SUSPENDED : 0, &id);
    p_printf("not set %lx\n", WaitForSingleObject(ev, 5));
    SetEvent(ev); ResumeThread(t[2]);
    for (i = 0; i < 4; i++) { WaitForSingleObject(t[i], INFINITE); GetExitCodeThread(t[i], &code); p_printf("thread %d exit %lu\n", i, code); CloseHandle(t[i]); }
    for (i = 0; WaitForSingleObject(sem, 0) == 0; i++);
    p_printf("total %ld sem %d %g\n", total, i, f);
}
static void files(void) {
    HANDLE h; DWORD n; char buf[64]; WIN32_FIND_DATAA fd; WIN32_FIND_DATAW fw; char *part; SYSTEMTIME st = { 2005, 11, 0, 7, 13, 14, 15, 500 }, s2; FILETIME ft; int i;
    CreateDirectoryA("dt_Dir", 0); i = CreateDirectoryA("DT_dir", 0); p_printf("again %d %lu\n", i, GetLastError());
    h = CreateFileA("dt_dir\\Alpha.txt", GENERIC_READ | GENERIC_WRITE, 0, 0, CREATE_ALWAYS, 0, 0);
    WriteFile(h, "hello world", 11, &n, 0); p_printf("wrote %lu size %lu\n", n, GetFileSize(h, 0));
    p_printf("seek %lu %lu\n", SetFilePointer(h, -5, 0, FILE_END), SetFilePointer(h, 1, 0, FILE_CURRENT));
    p_memset(buf, 0, 64); ReadFile(h, buf, 60, &n, 0); p_printf("read %lu %s\n", n, buf); CloseHandle(h);
    CopyFileA("dt_dir/alpha.TXT", "dt_dir\\beta.txt", TRUE); p_printf("copy twice %d %lu\n", CopyFileA("dt_dir\\alpha.txt", "dt_dir\\beta.txt", TRUE), GetLastError());
    MoveFileW(L"dt_dir\\beta.txt", L"dt_dir\\Gamma.dat");
    h = FindFirstFileA("dt_dir\\*.*", &fd);
    if (h != INVALID_HANDLE_VALUE) { do if (fd.cFileName[0] != '.') p_printf("found %s %lu dir %d\n", fd.cFileName, fd.nFileSizeLow, !!(fd.dwFileAttributes & 16)); while (FindNextFileA(h, &fd)); p_printf("end %lu\n", GetLastError()); FindClose(h); }
    h = FindFirstFileW(L"dt_dir\\*.dat", &fw); p_printf("wide %S\n", fw.cFileName); FindClose(h);
    p_printf("missing %d %lu %lx\n", CreateFileA("dt_dir\\nope", GENERIC_READ, 0, 0, OPEN_EXISTING, 0, 0) == INVALID_HANDLE_VALUE, GetLastError(), GetFileAttributesA("dt_dir\\nope"));
    p_printf("delete %d %d\n", DeleteFileA("dt_dir\\alpha.txt"), DeleteFileA("dt_dir\\alpha.txt")); DeleteFileA("dt_dir\\gamma.dat");
    p_printf("rmdir %d\n", RemoveDirectoryA("dt_dir")); p_printf("gone %lx\n", GetFileAttributesA("dt_dir"));
    GetFullPathNameA("C:\\a\\.\\b\\..\\c.txt", 64, buf, &part); p_printf("full %s %s\n", buf, part);
    SystemTimeToFileTime(&st, &ft); FileTimeToSystemTime(&ft, &s2);
    p_printf("time %08lx%08lx %d-%d-%d dow %d %d:%d:%d.%d\n", ft.dwHighDateTime, ft.dwLowDateTime, s2.wYear, s2.wMonth, s2.wDay, s2.wDayOfWeek, s2.wHour, s2.wMinute, s2.wSecond, s2.wMilliseconds);
    for (i = -3; i < 4; i++) p_printf("muldiv %d\n", MulDiv(i * 7, 5, 2));
}
void __cdecl start(void) {
    crt = LoadLibraryA("msvcr71.dll");
#define N(n) p_##n = need(crt, #n);
    N(printf) N(sprintf) N(sscanf) N(strtod) N(strtol) N(qsort) N(malloc) N(realloc) N(free) N(memmove) N(memset) N(memcmp) N(strstr) N(toupper) N(strcspn) N(strspn) N(strpbrk)
    N(isalpha) N(rand) N(srand) N(longjmp) N(fflush) N(sin) N(cos) N(tan) N(atan2) N(exp) N(log) N(pow) N(sqrt) N(fmod) N(floor) N(ceil) N(atan) N(exit)
    p_printf("start\n");
    alu(); bitstrings(); crtests(); math(); exceptions(); seh(); threads(); files();
    core = LoadLibraryA("Core.dll");
    p_printf("core %d\n", core != 0);
    if (core) corelib();
    p_printf("done\n");
    p_fflush(0);
    p_exit(0);
}
