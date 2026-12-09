// Medium-agnostic 6-message container port (`SurfacePort` v1) for native Apple hosts
// (macOS / iOS / iPadOS SwiftUI) embedding collaborative surfaces either in-process or over
// `WKScriptMessageHandler` JSON.
//
// Wire-identical to `collab_guard::surface_port` (Rust) and `@fourthplaces/surface-port` (TypeScript).

import Foundation

public enum SurfacePortConstants {
    public static let version: UInt8 = 1
    public static let channel = "fourthplaces:surface-port"

    /// Canonical calm muted editorial participant palette (wire-identical to Rust & TS).
    public static let participantPalette: [String] = [
        "#5B84A6", // muted slate blue
        "#C67D3B", // warm ochre
        "#3F8B6D", // calm sage
        "#7E6B9B", // muted plum
        "#B8863B", // soft amber
        "#4B8D8B", // muted teal
        "#B46552", // soft terracotta
        "#5E6E9E", // dusty indigo
    ]

    public static func paletteColor(forSlot slot: Int) -> String {
        let len = participantPalette.count
        let idx = ((slot % len) + len) % len
        return participantPalette[idx]
    }
}

public enum PrincipalKind: String, Codable, Equatable, Sendable {
    case human = "human"
    case personalAgent = "personal_agent"
    case serviceAgent = "service_agent"
}

public enum SurfaceCoeditCapability: String, Codable, Equatable, Sendable {
    case independent = "independent"
    case singleDriver = "single_driver"
    case shared = "shared"
}

public struct BatonHolder: Codable, Equatable, Sendable {
    public let sessionId: String
    public let principalId: String
    public let label: String
    public let kind: PrincipalKind
    public let onBehalfOf: String?
    public let paletteSlot: UInt8?
    public let activityLabel: String?
    public let claimedAtMs: UInt64
    public let lastInputAtMs: UInt64
}

public struct NeedsHumanPrompt: Codable, Equatable, Sendable {
    public let forPrincipalId: String?
    public let reason: String
    public let sinceMs: UInt64
}

public struct BatonSnapshot: Codable, Equatable, Sendable {
    public let holder: BatonHolder?
    public let pausedAgent: BatonHolder?
    public let needsHuman: NeedsHumanPrompt?
    public let epoch: UInt64
}

public struct SurfacePing: Codable, Equatable, Sendable {
    public let pingId: UInt64
    public let surfaceId: String
    public let sessionId: String
    public let principalId: String
    public let label: String
    public let paletteSlot: UInt8
    public let normX: Float
    public let normY: Float
    public let caption: String?
    public let atMs: UInt64
    public let expiresAtMs: UInt64
}

/// Messages sent from an embedded app to its host container (`App -> Host`).
public enum SurfaceAppMessage: Equatable, Sendable, Codable {
    case capabilities(coedit: SurfaceCoeditCapability, supportsFollow: Bool, supportsFocus: Bool)
    case engagement(engaged: Bool, surfaceId: String?)
    case activity(summary: String?, targetId: String?, interactiveDriver: String?)
    case following(targetPrincipalId: String?)

    private enum CodingKeys: String, CodingKey {
        case type, v, coedit, supportsFollow, supportsFocus, engaged, surfaceId
        case summary, targetId, interactiveDriver, targetPrincipalId
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let v = try c.decode(UInt8.self, forKey: .v)
        guard v == SurfacePortConstants.version else {
            throw DecodingError.dataCorruptedError(forKey: .v, in: c, debugDescription: "Unsupported SurfacePort version \(v)")
        }
        let kind = try c.decode(String.self, forKey: .type)
        switch kind {
        case "capabilities":
            self = .capabilities(
                coedit: try c.decode(SurfaceCoeditCapability.self, forKey: .coedit),
                supportsFollow: try c.decodeIfPresent(Bool.self, forKey: .supportsFollow) ?? false,
                supportsFocus: try c.decodeIfPresent(Bool.self, forKey: .supportsFocus) ?? false
            )
        case "engagement":
            self = .engagement(
                engaged: try c.decode(Bool.self, forKey: .engaged),
                surfaceId: try c.decodeIfPresent(String.self, forKey: .surfaceId)
            )
        case "activity":
            self = .activity(
                summary: try c.decodeIfPresent(String.self, forKey: .summary),
                targetId: try c.decodeIfPresent(String.self, forKey: .targetId),
                interactiveDriver: try c.decodeIfPresent(String.self, forKey: .interactiveDriver)
            )
        case "following":
            self = .following(
                targetPrincipalId: try c.decodeIfPresent(String.self, forKey: .targetPrincipalId)
            )
        default:
            throw DecodingError.dataCorruptedError(forKey: .type, in: c, debugDescription: "Unknown SurfaceAppMessage type \(kind)")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(SurfacePortConstants.version, forKey: .v)
        switch self {
        case let .capabilities(coedit, supportsFollow, supportsFocus):
            try c.encode("capabilities", forKey: .type)
            try c.encode(coedit, forKey: .coedit)
            try c.encode(supportsFollow, forKey: .supportsFollow)
            try c.encode(supportsFocus, forKey: .supportsFocus)
        case let .engagement(engaged, surfaceId):
            try c.encode("engagement", forKey: .type)
            try c.encode(engaged, forKey: .engaged)
            try c.encodeIfPresent(surfaceId, forKey: .surfaceId)
        case let .activity(summary, targetId, interactiveDriver):
            try c.encode("activity", forKey: .type)
            try c.encodeIfPresent(summary, forKey: .summary)
            try c.encodeIfPresent(targetId, forKey: .targetId)
            try c.encodeIfPresent(interactiveDriver, forKey: .interactiveDriver)
        case let .following(targetPrincipalId):
            try c.encode("following", forKey: .type)
            try c.encodeIfPresent(targetPrincipalId, forKey: .targetPrincipalId)
        }
    }
}

/// Messages sent from a host container into an embedded app (`Host -> App`).
public enum SurfaceHostMessage: Equatable, Sendable, Codable {
    case follow(targetPrincipalId: String?)
    case focus(targetId: String, forPrincipalId: String?)

    private enum CodingKeys: String, CodingKey {
        case type, v, targetPrincipalId, targetId, forPrincipalId
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let v = try c.decode(UInt8.self, forKey: .v)
        guard v == SurfacePortConstants.version else {
            throw DecodingError.dataCorruptedError(forKey: .v, in: c, debugDescription: "Unsupported SurfacePort version \(v)")
        }
        let kind = try c.decode(String.self, forKey: .type)
        switch kind {
        case "follow":
            self = .follow(
                targetPrincipalId: try c.decodeIfPresent(String.self, forKey: .targetPrincipalId)
            )
        case "focus":
            self = .focus(
                targetId: try c.decode(String.self, forKey: .targetId),
                forPrincipalId: try c.decodeIfPresent(String.self, forKey: .forPrincipalId)
            )
        default:
            throw DecodingError.dataCorruptedError(forKey: .type, in: c, debugDescription: "Unknown SurfaceHostMessage type \(kind)")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(SurfacePortConstants.version, forKey: .v)
        switch self {
        case let .follow(targetPrincipalId):
            try c.encode("follow", forKey: .type)
            try c.encodeIfPresent(targetPrincipalId, forKey: .targetPrincipalId)
        case let .focus(targetId, forPrincipalId):
            try c.encode("focus", forKey: .type)
            try c.encode(targetId, forKey: .targetId)
            try c.encodeIfPresent(forPrincipalId, forKey: .forPrincipalId)
        }
    }
}

/// Host-side receiver implemented by native SwiftUI Mothership containers.
public protocol SurfacePortHostDelegate: AnyObject, Sendable {
    func surfacePort(surfaceId: String, didReceive message: SurfaceAppMessage)
}

/// Client-side receiver implemented by native embedded collaborative apps (e.g. Dotwork SwiftUI).
public protocol SurfacePortClientDelegate: AnyObject, Sendable {
    func surfacePortDidReceiveHostMessage(_ message: SurfaceHostMessage)
}

/// Direct zero-overhead in-process bridge for native SwiftUI containers (nil/no-op when standalone).
public final class InProcessSurfacePort: @unchecked Sendable {
    public let surfaceId: String
    public weak var hostDelegate: SurfacePortHostDelegate?
    public weak var clientDelegate: SurfacePortClientDelegate?

    public init(surfaceId: String) {
        self.surfaceId = surfaceId
    }

    public func sendToHost(_ message: SurfaceAppMessage) {
        hostDelegate?.surfacePort(surfaceId: surfaceId, didReceive: message)
    }

    public func sendToClient(_ message: SurfaceHostMessage) {
        clientDelegate?.surfacePortDidReceiveHostMessage(message)
    }
}
