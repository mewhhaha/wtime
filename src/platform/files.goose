namespace wosapi;

// Slots shared by the cross-linker and the trusted platform adapters.
let DARWIN: const u8[:][73] = [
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
    "_geteuid",
    "_dispatch_semaphore_create",
    "_dispatch_semaphore_wait",
    "_dispatch_semaphore_signal",
    "_dispatch_release",
    "_access",
    "_posix_spawnattr_init",
    "_posix_spawnattr_destroy",
    "_posix_spawnattr_setflags",
    "_posix_spawnattr_setpgroup",
    "_posix_spawn_file_actions_init",
    "_posix_spawn_file_actions_destroy",
    "_posix_spawn_file_actions_addopen",
    "_posix_spawn_file_actions_addinherit_np",
    "_posix_spawn_file_actions_addchdir_np",
    "_posix_spawn",
    "_waitpid",
    "_kill",
    "_usleep",
    "_socket",
    "_poll",
    "_ioctl",
    "_bind",
    "_connect",
    "_listen",
    "_accept",
    "_getsockname",
    "_getpeername",
    "_shutdown",
    "_getsockopt",
    "_setsockopt",
    "_sendto",
    "_recvfrom",
    "_DNSServiceGetAddrInfo",
    "_DNSServiceRefSockFD",
    "_DNSServiceProcessResult",
    "_DNSServiceRefDeallocate",
    "_calloc",
    "_free",
    "_memcpy",
    "_socketpair",
    "__NSGetExecutablePath",
    "_posix_spawn_file_actions_adddup2",
    "_kqueue",
    "_kevent",
    "_sigaction",
    "_sysconf",
    "_pthread_create",
    "_pthread_join",
    "_pthread_attr_init",
    "_pthread_attr_setstacksize",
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
let DARWIN_geteuid: i64 = 22;

let DARWIN_dispatch_semaphore_create: i64 = 23;
let DARWIN_dispatch_semaphore_wait: i64 = 24;
let DARWIN_dispatch_semaphore_signal: i64 = 25;
let DARWIN_dispatch_release: i64 = 26;

let WINDOWS: const u8[:][77] = [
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
    "GetFullPathNameW",
    "NtCreateFile",
    "NtSetInformationFile",
    "NtQueryInformationFile",
    "NtReadFile",
    "NtWriteFile",
    "NtFlushBuffersFile",
    "NtQueryDirectoryFile",
    "NtFsControlFile",
    "RtlNtStatusToDosError",
    "NtOpenProcessToken",
    "NtQueryInformationToken",
    "NtQuerySecurityObject",
    "CreateSemaphoreW",
    "WaitForSingleObject",
    "ReleaseSemaphore",
    "GetEnvironmentVariableW",
    "CreateProcessW",
    "CreateJobObjectW",
    "AssignProcessToJobObject",
    "TerminateJobObject",
    "ResumeThread",
    "TerminateProcess",
    "GetExitCodeProcess",
    "GetStdHandle",
    "Sleep",
    "PeekNamedPipe",
    "SetHandleInformation",
    "WSAStartup",
    "WSACleanup",
    "WSASocketW",
    "WSAGetLastError",
    "WSAPoll",
    "ioctlsocket",
    "closesocket",
    "bind",
    "connect",
    "listen",
    "accept",
    "getsockname",
    "getpeername",
    "shutdown",
    "getsockopt",
    "setsockopt",
    "sendto",
    "recvfrom",
    "GetAddrInfoExW",
    "GetAddrInfoExOverlappedResult",
    "GetAddrInfoExCancel",
    "FreeAddrInfoExW",
    "CreateEventW",
    "VirtualAlloc",
    "VirtualFree",
    "RtlMoveMemory",
    "WSADuplicateSocketW",
    "CreatePipe",
    "ReadFile",
    "WriteFile",
    "GetModuleFileNameW",
    "SetInformationJobObject",
    "InitializeProcThreadAttributeList",
    "UpdateProcThreadAttribute",
    "DeleteProcThreadAttributeList",
    "SetEvent",
    "SetConsoleCtrlHandler",
    "GetActiveProcessorCount",
    "CreateThread",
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
let WINDOWS_GetFullPathNameW: i64 = 10;
let WINDOWS_NtCreateFile: i64 = 11;
let WINDOWS_NtSetInformationFile: i64 = 12;
let WINDOWS_NtQueryInformationFile: i64 = 13;
let WINDOWS_NtReadFile: i64 = 14;
let WINDOWS_NtWriteFile: i64 = 15;
let WINDOWS_NtFlushBuffersFile: i64 = 16;
let WINDOWS_NtQueryDirectoryFile: i64 = 17;
let WINDOWS_NtFsControlFile: i64 = 18;
let WINDOWS_RtlNtStatusToDosError: i64 = 19;

let WINDOWS_NtOpenProcessToken: i64 = 20;
let WINDOWS_NtQueryInformationToken: i64 = 21;
let WINDOWS_NtQuerySecurityObject: i64 = 22;

let WINDOWS_CreateSemaphoreW: i64 = 23;
let WINDOWS_WaitForSingleObject: i64 = 24;
let WINDOWS_ReleaseSemaphore: i64 = 25;

let NTDLL: i64 = 11;
let NTDLL_END: i64 = 23;

let DARWIN_access: i64 = 27;
let DARWIN_posix_spawnattr_init: i64 = 28;
let DARWIN_posix_spawnattr_destroy: i64 = 29;
let DARWIN_posix_spawnattr_setflags: i64 = 30;
let DARWIN_posix_spawnattr_setpgroup: i64 = 31;
let DARWIN_posix_spawn_file_actions_init: i64 = 32;
let DARWIN_posix_spawn_file_actions_destroy: i64 = 33;
let DARWIN_posix_spawn_file_actions_addopen: i64 = 34;
let DARWIN_posix_spawn_file_actions_addinherit_np: i64 = 35;
let DARWIN_posix_spawn_file_actions_addchdir_np: i64 = 36;
let DARWIN_posix_spawn: i64 = 37;
let DARWIN_waitpid: i64 = 38;
let DARWIN_kill: i64 = 39;
let DARWIN_usleep: i64 = 40;

let WINDOWS_GetEnvironmentVariableW: i64 = 26;
let WINDOWS_CreateProcessW: i64 = 27;
let WINDOWS_CreateJobObjectW: i64 = 28;
let WINDOWS_AssignProcessToJobObject: i64 = 29;
let WINDOWS_TerminateJobObject: i64 = 30;
let WINDOWS_ResumeThread: i64 = 31;
let WINDOWS_TerminateProcess: i64 = 32;
let WINDOWS_GetExitCodeProcess: i64 = 33;
let WINDOWS_GetStdHandle: i64 = 34;

let DARWIN_socket: i64 = 41;
let DARWIN_poll: i64 = 42;
let DARWIN_ioctl: i64 = 43;
let DARWIN_bind: i64 = 44;
let DARWIN_connect: i64 = 45;
let DARWIN_listen: i64 = 46;
let DARWIN_accept: i64 = 47;
let DARWIN_getsockname: i64 = 48;
let DARWIN_getpeername: i64 = 49;
let DARWIN_shutdown: i64 = 50;
let DARWIN_getsockopt: i64 = 51;
let DARWIN_setsockopt: i64 = 52;
let DARWIN_sendto: i64 = 53;
let DARWIN_recvfrom: i64 = 54;

let WINDOWS_Sleep: i64 = 35;
let WINDOWS_PeekNamedPipe: i64 = 36;
let WINDOWS_SetHandleInformation: i64 = 37;
let WINDOWS_WSAStartup: i64 = 38;
let WINDOWS_WSACleanup: i64 = 39;
let WINDOWS_WSASocketW: i64 = 40;
let WINDOWS_WSAGetLastError: i64 = 41;
let WINDOWS_WSAPoll: i64 = 42;
let WINDOWS_ioctlsocket: i64 = 43;
let WINDOWS_closesocket: i64 = 44;
let WINDOWS_bind: i64 = 45;
let WINDOWS_connect: i64 = 46;
let WINDOWS_listen: i64 = 47;
let WINDOWS_accept: i64 = 48;
let WINDOWS_getsockname: i64 = 49;
let WINDOWS_getpeername: i64 = 50;
let WINDOWS_shutdown: i64 = 51;
let WINDOWS_getsockopt: i64 = 52;
let WINDOWS_setsockopt: i64 = 53;
let WINDOWS_sendto: i64 = 54;
let WINDOWS_recvfrom: i64 = 55;

// WASI poll records carry a signed 32-bit descriptor on all hosts.
let SOCKET_TAG: i64 = 0x40000000;

let DARWIN_DNSServiceGetAddrInfo: i64 = 55;
let DARWIN_DNSServiceRefSockFD: i64 = 56;
let DARWIN_DNSServiceProcessResult: i64 = 57;
let DARWIN_DNSServiceRefDeallocate: i64 = 58;
let DARWIN_calloc: i64 = 59;
let DARWIN_free: i64 = 60;
let DARWIN_memcpy: i64 = 61;

let WINDOWS_GetAddrInfoExW: i64 = 56;
let WINDOWS_GetAddrInfoExOverlappedResult: i64 = 57;
let WINDOWS_GetAddrInfoExCancel: i64 = 58;
let WINDOWS_FreeAddrInfoExW: i64 = 59;
let WINDOWS_CreateEventW: i64 = 60;
let WINDOWS_VirtualAlloc: i64 = 61;
let WINDOWS_VirtualFree: i64 = 62;
let WINDOWS_RtlMoveMemory: i64 = 63;

let WAIT_EVENT: i64 = 0x20000000;

let DARWIN_socketpair: i64 = 62;

let WINDOWS_WSADuplicateSocketW: i64 = 64;
let WINDOWS_CreatePipe: i64 = 65;
let WINDOWS_ReadFile: i64 = 66;
let WINDOWS_WriteFile: i64 = 67;
let WINDOWS_GetModuleFileNameW: i64 = 68;
let WINDOWS_SetInformationJobObject: i64 = 69;
let WINDOWS_InitializeProcThreadAttributeList: i64 = 70;
let WINDOWS_UpdateProcThreadAttribute: i64 = 71;
let WINDOWS_DeleteProcThreadAttributeList: i64 = 72;
let WINDOWS_SetEvent: i64 = 73;
let WINDOWS_SetConsoleCtrlHandler: i64 = 74;
let WINDOWS_GetActiveProcessorCount: i64 = 75;
let WINDOWS_CreateThread: i64 = 76;

let DARWIN_NSGetExecutablePath: i64 = 63;
let DARWIN_posix_spawn_file_actions_adddup2: i64 = 64;
let DARWIN_kqueue: i64 = 65;
let DARWIN_kevent: i64 = 66;
let DARWIN_sigaction: i64 = 67;
let DARWIN_sysconf: i64 = 68;
