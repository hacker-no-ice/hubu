// Linked into hubu and gongbu-server. Only the wrapping key crosses the ABI.
// No provider secrets, passphrases, file access, logging or subprocesses here.
import CryptoKit
import Foundation
import LocalAuthentication
import Security

private typealias EnclaveKey = SecureEnclave.P256.KeyAgreement.PrivateKey

// Output buffers are supplied by enclave.rs. Return the opaque blob length,
// or zero on any error. Creating a key never authorizes writing a vault.
@_cdecl("hubu_enclave_create")
public func create(_ blob: UnsafeMutablePointer<UInt8>, _ capacity: Int,
                   _ peer: UnsafeMutablePointer<UInt8>) -> Int {
    autoreleasepool {
        let context = LAContext()
        context.interactionNotAllowed = true
        guard SecureEnclave.isAvailable,
              let acl = SecAccessControlCreateWithFlags(
                nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
                [.privateKeyUsage, .biometryCurrentSet], nil),
              let key = try? EnclaveKey(accessControl: acl, authenticationContext: context)
        else { return 0 }
        let opaque = key.dataRepresentation
        let ephemeral = P256.KeyAgreement.PrivateKey().publicKey.x963Representation
        guard !opaque.isEmpty, opaque.count <= capacity, ephemeral.count == 65 else { return 0 }
        opaque.copyBytes(to: blob, count: opaque.count)
        ephemeral.copyBytes(to: peer, count: 65)
        return opaque.count
    }
}

private func derive(_ shared: SharedSecret, _ encoded: Data, _ opaque: Data,
                    _ output: UnsafeMutablePointer<UInt8>) {
    let derived = shared.hkdfDerivedSymmetricKey(
        using: SHA256.self, salt: Data("hubu-vault/v1/touch-id/wrap".utf8),
        sharedInfo: encoded + opaque, outputByteCount: 32)
    derived.withUnsafeBytes {
        UnsafeMutableRawBufferPointer(start: output, count: 32).copyMemory(from: $0)
    }
}

// A replaced vault could contain an enclave blob made without biometrics.
// Require an explicit interaction-denied result before prompting the owner.
private func requiresAuthentication(_ opaque: Data, _ peer: P256.KeyAgreement.PublicKey) -> Bool {
    let silent = LAContext()
    silent.interactionNotAllowed = true
    defer { silent.invalidate() }
    do {
        let key = try EnclaveKey(dataRepresentation: opaque, authenticationContext: silent)
        _ = try key.sharedSecretFromKeyAgreement(with: peer)
        return false
    } catch let error as LAError {
        return error.code == .notInteractive
    } catch {
        let status = error as NSError
        return status.domain == NSOSStatusErrorDomain && status.code == Int(errSecInteractionNotAllowed)
    }
}

// Use the gated private operation even on first write. A fresh LAContext
// scopes authentication to this operation. There is no passcode fallback.
@_cdecl("hubu_enclave_agree")
public func agree(_ blob: UnsafePointer<UInt8>, _ length: Int,
                  _ peer: UnsafePointer<UInt8>, _ purpose: Int32,
                  _ recipient: UnsafeMutablePointer<UInt8>,
                  _ output: UnsafeMutablePointer<UInt8>) -> Int32 {
    autoreleasepool {
        do {
            let opaque = Data(bytes: blob, count: length)
            let encoded = Data(bytes: peer, count: 65)
            let publicKey = try P256.KeyAgreement.PublicKey(x963Representation: encoded)
            guard requiresAuthentication(opaque, publicKey) else { return 0 }
            if purpose == 0 { return 2 } // Noninteractive test, no key material returned.
            let context = LAContext()
            defer { context.invalidate() }
            context.localizedFallbackTitle = ""
            switch purpose {
            case 1: context.localizedReason = "unlock the provider vault for hubu stack start"
            case 2: context.localizedReason = "update the provider vault with hubu provider-key set or import"
            default: return 0
            }
            let key = try EnclaveKey(dataRepresentation: opaque, authenticationContext: context)
            let shared = try key.sharedSecretFromKeyAgreement(with: publicKey)
            let destination = key.publicKey.x963Representation
            guard destination.count == 65 else { return 0 }
            destination.copyBytes(to: recipient, count: 65)
            derive(shared, encoded, opaque, output)
            return 1
        } catch {
            return 0
        }
    }
}

// Encapsulate to the authenticated recipient. Never reuse a previous sender
// key, even when re-encrypting a vault with the same Secure Enclave key.
@_cdecl("hubu_enclave_wrap")
public func wrap(_ blob: UnsafePointer<UInt8>, _ length: Int,
                 _ recipient: UnsafePointer<UInt8>, _ peer: UnsafeMutablePointer<UInt8>,
                 _ output: UnsafeMutablePointer<UInt8>) -> Int32 {
    autoreleasepool {
        do {
            let destination = try P256.KeyAgreement.PublicKey(
                x963Representation: Data(bytes: recipient, count: 65))
            let sender = P256.KeyAgreement.PrivateKey()
            let encoded = sender.publicKey.x963Representation
            guard encoded.count == 65 else { return 0 }
            let shared = try sender.sharedSecretFromKeyAgreement(with: destination)
            encoded.copyBytes(to: peer, count: 65)
            derive(shared, encoded, Data(bytes: blob, count: length), output)
            return 1
        } catch {
            return 0
        }
    }
}
