/* Test-only shim: no policy, caching, or retry changes. */
typedef struct {
  ULONGLONG Time;
  const char *Api, *Callback, *Site, *Side, *Category;
  volatile LONG Published;
} OVL_TEST_CALL;
static OVL_TEST_CALL TestCalls[32768];
static volatile LONG TestCallCount;
static __declspec(thread) const char *TestCallback;
static WCHAR TestCallPrefix[32768];

static ULONGLONG TestClock(void) {
  FILETIME T;
  GetSystemTimePreciseAsFileTime(&T);
  return ((ULONGLONG)T.dwHighDateTime << 32) | T.dwLowDateTime;
}
static PCWSTR TestRelative(PCWSTR Path, PCWSTR Root) {
  if (!Path || !Root) return NULL;
  SIZE_T Count = wcslen(Root);
  if (_wcsnicmp(Path, Root, Count) ||
      (Count && Root[Count-1] != L'\\' && Path[Count] && Path[Count] != L'\\'))
    return NULL;
  Path += Count;
  while (*Path == L'\\') ++Path;
  return Path;
}
static VOID TestStore(const char *Api, const char *Site, PCWSTR Path, ULONGLONG T) {
  LONG I = InterlockedIncrement(&TestCallCount) - 1;
  if (I >= ARRAYSIZE(TestCalls)) return;
  PCWSTR Rel = TestRelative(Path, g_UpperRoot);
  const char *Side = Rel ? "upper" : "unknown";
  if (!Rel && (Rel = TestRelative(Path, g_LowerRoot))) Side = "lower";
  const char *Category = "other";
  if (Rel) {
    if (!*Rel) Category = "root";
    else if (!_wcsicmp(Rel, L"plugins")) Category = "plugins-dir";
    else if (!_wcsnicmp(Rel, L"plugins\\", 8) &&
             !wcschr(Rel + 8, L'\\') && !wcschr(Rel + 8, L'.'))
      Category = "plugins-dir";
    else {
      PCWSTR Ext = wcsrchr(Rel, L'.');
      if (Ext && !_wcsicmp(Ext, L".dll")) Category = "dll";
    }
  }
  OVL_TEST_CALL *R = TestCalls + I;
  R->Time = T; R->Api = Api; R->Callback = TestCallback ? TestCallback : "none";
  R->Site = Site; R->Side = Side; R->Category = Category;
  InterlockedExchange(&R->Published, 1);
}
static DWORD TestAttr(const char *Site, PCWSTR Path) {
  ULONGLONG T = TestClock();
  DWORD Value = GetFileAttributesW(Path), Error = GetLastError();
  TestStore("attrs", Site, Path, T);
  SetLastError(Error);
  return Value;
}
static HANDLE TestOpen(const char *Site, PCWSTR Path, DWORD Access, DWORD Share,
    LPSECURITY_ATTRIBUTES Sa, DWORD Disposition, DWORD Flags, HANDLE Template) {
  ULONGLONG T = TestClock();
  HANDLE H = CreateFileW(Path, Access, Share, Sa, Disposition, Flags, Template);
  DWORD Error = GetLastError();
  TestStore("open", Site, Path, T);
  SetLastError(Error);
  return H;
}
static HANDLE TestFind(const char *Site, PCWSTR Path, FINDEX_INFO_LEVELS Level,
    LPVOID Data, FINDEX_SEARCH_OPS Search, LPVOID Filter, DWORD Flags) {
  ULONGLONG T = TestClock();
  HANDLE H = FindFirstFileExW(Path, Level, Data, Search, Filter, Flags);
  DWORD Error = GetLastError();
  TestStore("find-first", Site, Path, T);
  SetLastError(Error);
  return H;
}
static DWORD WINAPI TestWriteCalls(PVOID Param) {
  (void)Param;
  WCHAR Request[32768], Report[32768], Done[32768];
  if (swprintf_s(Request, ARRAYSIZE(Request), L"%ls.txt", TestCallPrefix) < 0 ||
      swprintf_s(Report, ARRAYSIZE(Report), L"%ls.csv", TestCallPrefix) < 0 ||
      swprintf_s(Done, ARRAYSIZE(Done), L"%ls.done", TestCallPrefix) < 0) return 1;
  for (unsigned I = 0; I != 1600; ++I) {
    FILE *In = NULL;
    if (_wfopen_s(&In, Request, L"rb") == 0 && In) {
      unsigned long long From, Until;
      int Got = fscanf_s(In, "%llu %llu", &From, &Until);
      fclose(In);
      if (Got != 2 || From >= Until) return 2;
      FILE *Out = NULL;
      if (_wfopen_s(&Out, Report, L"wb") || !Out) return 3;
      LONG Count = InterlockedCompareExchange(&TestCallCount, 0, 0);
      if (Count >= ARRAYSIZE(TestCalls)) { fclose(Out); return 4; }
      fputs("api,callback,site,side,category\n", Out);
      for (LONG K = 0; K < Count; K++) {
        OVL_TEST_CALL *R = TestCalls + K;
        if (!InterlockedCompareExchange(&R->Published, 0, 0) ||
            R->Time < From || R->Time > Until) continue;
        fprintf(Out, "%s,%s,%s,%s,%s\n", R->Api, R->Callback, R->Site, R->Side, R->Category);
      }
      if (fclose(Out)) return 5;
      FILE *Marker = NULL;
      if (_wfopen_s(&Marker, Done, L"wb") || !Marker) return 6;
      fclose(Marker);
      return 0;
    }
    Sleep(15);
  }
  return 7;
}
static VOID TestStartCalls(void) {
  DWORD N = GetEnvironmentVariableW(L"WIN_APPIMG_TEST_OVL_CALLS", TestCallPrefix, ARRAYSIZE(TestCallPrefix));
  if (N && N < ARRAYSIZE(TestCallPrefix)) {
    HANDLE H = CreateThread(NULL, 0, TestWriteCalls, NULL, 0, NULL);
    if (H) CloseHandle(H);
  }
}
#define GetFileAttributesW(Path) TestAttr(__FUNCTION__, (Path))
#define CreateFileW(...) TestOpen(__FUNCTION__, __VA_ARGS__)
#define FindFirstFileExW(...) TestFind(__FUNCTION__, __VA_ARGS__)
