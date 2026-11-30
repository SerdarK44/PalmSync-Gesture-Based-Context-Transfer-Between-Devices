using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using Microsoft.Win32.SafeHandles;

namespace PalmSync.Tray.Services;

/// Checks that an update installer really is signed by the PalmSync
/// certificate: WinVerifyTrust verifies that the signature covers the file
/// (not just that a certificate is embedded), and the signer is compared to
/// the certificate pinned here — not to a file that could be replaced.
public static class Authenticode
{
    /// SHA-256 of the PalmSync code-signing certificate
    /// (installer/PalmSync-PublicCert.cer, CN=PalmSync (Self-Signed),
    /// SHA-1 B66EE23B2037FAB887B6E6A4348CFBEEAC5C9A6B, valid until 2031).
    public const string PinnedCertSha256 = "B0439FA3613F5C96B458DADB21F4A2E121DBA23FA91F6F0C6804F062E9A90A03";

    /// Null when `file` (read through the open `handle`, so what is checked
    /// is what will run) carries a valid PalmSync signature; otherwise why not.
    public static string? VerifyPalmSync(string file, SafeFileHandle handle)
    {
        var status = WinVerifyTrust(file, handle);
        // The certificate is self-signed: on a machine where it is not in the
        // trusted roots the chain is "untrusted", but the signature itself
        // was still verified. The pin below decides who the signer is.
        if (status is not (0 or CERT_E_UNTRUSTEDROOT or CERT_E_CHAINING))
        {
            return status switch
            {
                TRUST_E_NOSIGNATURE => "Kurulum dosyası imzalı değil.",
                TRUST_E_BAD_DIGEST => "Kurulum dosyasının imzası dosyayla uyuşmuyor (dosya değiştirilmiş).",
                _ => $"İmza doğrulanamadı (0x{status:X8}).",
            };
        }

        try
        {
#pragma warning disable SYSLIB0057
            using var signer = new X509Certificate2(X509Certificate.CreateFromSignedFile(file));
#pragma warning restore SYSLIB0057
            var sha256 = signer.GetCertHashString(HashAlgorithmName.SHA256);
            if (!string.Equals(sha256, PinnedCertSha256, StringComparison.OrdinalIgnoreCase))
                return $"Kurulum dosyası başka bir sertifikayla imzalanmış ({signer.Subject}).";
        }
        catch (CryptographicException ex)
        {
            return "İmzalayan sertifika okunamadı: " + ex.Message;
        }
        return null;
    }

    // ── WinVerifyTrust ──────────────────────────────────────

    private const uint CERT_E_UNTRUSTEDROOT = 0x800B0109;
    private const uint CERT_E_CHAINING = 0x800B010A;
    private const uint TRUST_E_NOSIGNATURE = 0x800B0100;
    private const uint TRUST_E_BAD_DIGEST = 0x80096010;

    private static readonly Guid WINTRUST_ACTION_GENERIC_VERIFY_V2 = new("00AAC56B-CD44-11d0-8CC2-00C04FC295EE");

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct WINTRUST_FILE_INFO
    {
        public uint cbStruct;
        public string pcwszFilePath;
        public IntPtr hFile;
        public IntPtr pgKnownSubject;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct WINTRUST_DATA
    {
        public uint cbStruct;
        public IntPtr pPolicyCallbackData;
        public IntPtr pSIPClientData;
        public uint dwUIChoice;
        public uint fdwRevocationChecks;
        public uint dwUnionChoice;
        public IntPtr pFile;
        public uint dwStateAction;
        public IntPtr hWVTStateData;
        public IntPtr pwszURLReference;
        public uint dwProvFlags;
        public uint dwUIContext;
        public IntPtr pSignatureSettings;
    }

    [DllImport("wintrust.dll", ExactSpelling = true, SetLastError = false, CharSet = CharSet.Unicode)]
    private static extern uint WinVerifyTrust(IntPtr hwnd, [MarshalAs(UnmanagedType.LPStruct)] Guid action, ref WINTRUST_DATA data);

    private static uint WinVerifyTrust(string file, SafeFileHandle handle)
    {
        const uint WTD_UI_NONE = 2, WTD_REVOKE_NONE = 0, WTD_CHOICE_FILE = 1;
        const uint WTD_STATEACTION_VERIFY = 1, WTD_STATEACTION_CLOSE = 2;
        const uint WTD_CACHE_ONLY_URL_RETRIEVAL = 0x1000;

        var fileInfo = new WINTRUST_FILE_INFO
        {
            cbStruct = (uint)Marshal.SizeOf<WINTRUST_FILE_INFO>(),
            pcwszFilePath = file,
            hFile = handle.DangerousGetHandle(),
        };
        var pFile = Marshal.AllocHGlobal(Marshal.SizeOf<WINTRUST_FILE_INFO>());
        try
        {
            Marshal.StructureToPtr(fileInfo, pFile, false);
            var data = new WINTRUST_DATA
            {
                cbStruct = (uint)Marshal.SizeOf<WINTRUST_DATA>(),
                dwUIChoice = WTD_UI_NONE,
                fdwRevocationChecks = WTD_REVOKE_NONE,
                dwUnionChoice = WTD_CHOICE_FILE,
                pFile = pFile,
                dwStateAction = WTD_STATEACTION_VERIFY,
                dwProvFlags = WTD_CACHE_ONLY_URL_RETRIEVAL,
            };
            var result = WinVerifyTrust(IntPtr.Zero, WINTRUST_ACTION_GENERIC_VERIFY_V2, ref data);
            data.dwStateAction = WTD_STATEACTION_CLOSE;
            WinVerifyTrust(IntPtr.Zero, WINTRUST_ACTION_GENERIC_VERIFY_V2, ref data);
            return result;
        }
        finally
        {
            Marshal.DestroyStructure<WINTRUST_FILE_INFO>(pFile);
            Marshal.FreeHGlobal(pFile);
        }
    }
}
