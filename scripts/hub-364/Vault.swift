// HUB-364 feasibility probe only. No profile, provider key or Keychain item.
import CryptoKit
import Foundation
import LocalAuthentication
import Security

typealias EnclaveKey = SecureEnclave.P256.KeyAgreement.PrivateKey
let label = Data("hubu/HUB-364/wrap".utf8)
let sample = Data("synthetic vault payload".utf8)

enum Failure: Error { case usage, unavailable, accessControl, invalidPayload }

struct Fixture: Codable {
    let blob: Data
    let ephemeralPublic: Data
    let wrappedKey: Data
    let payload: Data
}

func wrappingKey(_ shared: SharedSecret) -> SymmetricKey {
    shared.hkdfDerivedSymmetricKey(using: SHA256.self, salt: label,
                                   sharedInfo: Data(), outputByteCount: 32)
}

func create(_ url: URL, protected: Bool, context: LAContext) throws {
    let flags: SecAccessControlCreateFlags = protected
        ? [.privateKeyUsage, .biometryCurrentSet] : [.privateKeyUsage]
    guard let acl = SecAccessControlCreateWithFlags(
        nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, flags, nil
    ) else { throw Failure.accessControl }
    let key = try EnclaveKey(accessControl: acl, authenticationContext: context)
    let ephemeral = P256.KeyAgreement.PrivateKey()
    let shared = try ephemeral.sharedSecretFromKeyAgreement(with: key.publicKey)
    let dataKey = SymmetricKey(size: .bits256)
    let wrapped = try dataKey.withUnsafeBytes {
        try ChaChaPoly.seal(Data($0), using: wrappingKey(shared), authenticating: label)
    }
    let fixture = Fixture(
        blob: key.dataRepresentation, ephemeralPublic: ephemeral.publicKey.x963Representation,
        wrappedKey: wrapped.combined,
        payload: try ChaChaPoly.seal(sample, using: dataKey, authenticating: label).combined
    )
    try JSONEncoder().encode(fixture).write(to: url, options: .withoutOverwriting)
    print(protected ? "created biometric fixture" : "created control fixture")
}

func openFixture(_ url: URL, context: LAContext) throws {
    let fixture = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: url))
    let key = try EnclaveKey(dataRepresentation: fixture.blob, authenticationContext: context)
    let peer = try P256.KeyAgreement.PublicKey(x963Representation: fixture.ephemeralPublic)
    let shared = try key.sharedSecretFromKeyAgreement(with: peer)
    let bytes = try ChaChaPoly.open(ChaChaPoly.SealedBox(combined: fixture.wrappedKey),
                                    using: wrappingKey(shared), authenticating: label)
    let result = try ChaChaPoly.open(ChaChaPoly.SealedBox(combined: fixture.payload),
                                     using: SymmetricKey(data: bytes), authenticating: label)
    guard bytes.count == 32, result == sample else { throw Failure.invalidPayload }
    print("verified synthetic payload")
}

do {
    umask(0o077)
    let args = CommandLine.arguments
    guard args.count == 3 else { throw Failure.usage }
    guard SecureEnclave.isAvailable else { throw Failure.unavailable }
    let context = LAContext()
    context.interactionNotAllowed = true
    let url = URL(fileURLWithPath: args[2])
    switch args[1] {
    case "create-control", "create":
        try create(url, protected: args[1] == "create", context: context)
    case "open-silent":
        try openFixture(url, context: context)
    case "open-with-touch":
        // Only the owner runs this action, in a fresh process.
        context.localizedReason = "test hubu stack start with a synthetic HUB-364 vault"
        context.interactionNotAllowed = false
        try openFixture(url, context: context)
    default:
        throw Failure.usage
    }
} catch {
    let status = error as NSError
    print("probe failed: \(status.domain) \(status.code)")
    exit(1)
}
