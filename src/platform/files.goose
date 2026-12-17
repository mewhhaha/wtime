namespace wosapi;

// Slots shared by the cross-linker and the trusted platform adapters.
let DARWIN: const u8[:][22] = [
    "_openat",
    "_close",
    "_dup",
    "_fstat",
    "_pread",
    "_pwrite",
    "_lseek",
    "_write",
    "_fsync",
    "_ftruncate",
    "_mkdirat",
    "_unlinkat",
    "_renameat",
    "_linkat",
    "_symlinkat",
    "_readlinkat",
    "_futimens",
    "_fcntl",
    "___getdirentries64",
    "_fstatat",
    "_fchmod",
    "_getpid",
];
let DARWIN_openat: i64 = 0;
let DARWIN_close: i64 = 1;
let DARWIN_dup: i64 = 2;
let DARWIN_fstat: i64 = 3;
let DARWIN_pread: i64 = 4;
let DARWIN_pwrite: i64 = 5;
let DARWIN_lseek: i64 = 6;
let DARWIN_write: i64 = 7;
let DARWIN_fsync: i64 = 8;
let DARWIN_ftruncate: i64 = 9;
let DARWIN_mkdirat: i64 = 10;
let DARWIN_unlinkat: i64 = 11;
let DARWIN_renameat: i64 = 12;
let DARWIN_linkat: i64 = 13;
let DARWIN_symlinkat: i64 = 14;
let DARWIN_readlinkat: i64 = 15;
let DARWIN_futimens: i64 = 16;
let DARWIN_fcntl: i64 = 17;
let DARWIN_getdirentries64: i64 = 18;
let DARWIN_fstatat: i64 = 19;
let DARWIN_fchmod: i64 = 20;
let DARWIN_getpid: i64 = 21;

let WINDOWS: const u8[:][19] = [
    "CreateFileW",
    "CloseHandle",
    "DuplicateHandle",
    "ReOpenFile",
    "GetFileInformationByHandle",
    "GetFileType",
    "SetFileTime",
    "GetLastError",
    "GetFinalPathNameByHandleW",
    "GetCurrentProcessId",
    "NtCreateFile",
    "NtSetInformationFile",
    "NtQueryInformationFile",
    "NtReadFile",
    "NtWriteFile",
    "NtFlushBuffersFile",
    "NtQueryDirectoryFile",
    "NtFsControlFile",
    "RtlNtStatusToDosError",
];
let WINDOWS_CreateFileW: i64 = 0;
let WINDOWS_CloseHandle: i64 = 1;
let WINDOWS_DuplicateHandle: i64 = 2;
let WINDOWS_ReOpenFile: i64 = 3;
let WINDOWS_GetFileInformationByHandle: i64 = 4;
let WINDOWS_GetFileType: i64 = 5;
let WINDOWS_SetFileTime: i64 = 6;
let WINDOWS_GetLastError: i64 = 7;
let WINDOWS_GetFinalPathNameByHandleW: i64 = 8;
let WINDOWS_GetCurrentProcessId: i64 = 9;
let WINDOWS_NtCreateFile: i64 = 10;
let WINDOWS_NtSetInformationFile: i64 = 11;
let WINDOWS_NtQueryInformationFile: i64 = 12;
let WINDOWS_NtReadFile: i64 = 13;
let WINDOWS_NtWriteFile: i64 = 14;
let WINDOWS_NtFlushBuffersFile: i64 = 15;
let WINDOWS_NtQueryDirectoryFile: i64 = 16;
let WINDOWS_NtFsControlFile: i64 = 17;
let WINDOWS_RtlNtStatusToDosError: i64 = 18;

let NTDLL: i64 = 10;
