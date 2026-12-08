// Medium-agnostic 6-message container port (`SurfacePort` v1) for native Apple hosts
// (macOS / iOS / iPadOS SwiftUI) embedding collaborative surfaces in-process without iframes.
//
// Wire-identical to `collab_guard::surface_port` (Rust) and `@fourthplaces/surface-port` (TypeScript).

import Foundation

public enum SurfacePortConstants {
    public static let version: UInt8 = 1
    public static let channel = "fourthplaces:surface-port"
}

public enum SurfaceCoeditCapability: String, Codable, Equatable, Sendable {
    case singleDriver = "single_driver"
    case shared = "shared"
}

/// Messages sent from an embedded app to its host container (`App -> Host`).
public enum SurfaceAppMessage: Equatable, Sendable {
    case capabilities(coedit: SurfaceCoeditCapability, supportsFollow: Bool, supportsFocus: Bool)
    case engagement(engaged: Bool, surfaceId: String?)
    case activity(summary: String?, targetId: String?, interactiveDriver: String?)
    case following(targetPrincipalId: String?)
}

/// Messages sent from a host container into an embedded app (`Host -> App`).
public enum SurfaceHostMessage: Equatable, Sendable {
    case follow(targetPrincipalId: String?)
    case focus(targetId: String, forPrincipalId: String?)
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
