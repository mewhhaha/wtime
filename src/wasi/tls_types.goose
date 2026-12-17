namespace wwasi;

// Only the creating context releases these handles. Request contexts borrow
// immutable settings. An open stream retains its own reference to the provider.
struct TlsConfig {
    client: i64 = 0,
    server: i64 = 0,
    default_roots: bool = true,
    invalid_roots: bool = false,
    borrowed: bool = false,
}

struct TlsStream {
    check_public: bool = false,
    alert: i64 = -1,
    session: i64 = 0,
    interest: u32 = 0,
    h2: bool = false,
}

// Spell the alert names as the reference WASI HTTP implementation does.
fn tls_alert_name(id: i64) -> const u8[:] {
    match id {
        0 => { return "CloseNotify"; },
        10 => { return "UnexpectedMessage"; },
        20 => { return "BadRecordMac"; },
        21 => { return "DecryptionFailed"; },
        22 => { return "RecordOverflow"; },
        30 => { return "DecompressionFailure"; },
        40 => { return "HandshakeFailure"; },
        41 => { return "NoCertificate"; },
        42 => { return "BadCertificate"; },
        43 => { return "UnsupportedCertificate"; },
        44 => { return "CertificateRevoked"; },
        45 => { return "CertificateExpired"; },
        46 => { return "CertificateUnknown"; },
        47 => { return "IllegalParameter"; },
        48 => { return "UnknownCA"; },
        49 => { return "AccessDenied"; },
        50 => { return "DecodeError"; },
        51 => { return "DecryptError"; },
        60 => { return "ExportRestriction"; },
        70 => { return "ProtocolVersion"; },
        71 => { return "InsufficientSecurity"; },
        80 => { return "InternalError"; },
        86 => { return "InappropriateFallback"; },
        90 => { return "UserCanceled"; },
        100 => { return "NoRenegotiation"; },
        109 => { return "MissingExtension"; },
        110 => { return "UnsupportedExtension"; },
        111 => { return "CertificateUnobtainable"; },
        112 => { return "UnrecognisedName"; },
        113 => { return "BadCertificateStatusResponse"; },
        114 => { return "BadCertificateHashValue"; },
        115 => { return "UnknownPSKIdentity"; },
        116 => { return "CertificateRequired"; },
        120 => { return "NoApplicationProtocol"; },
        121 => { return "EncryptedClientHelloRequired"; },
        _ => { return "Unknown"; }
    }
}
