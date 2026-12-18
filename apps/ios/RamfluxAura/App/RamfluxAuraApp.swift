import SwiftUI

@main
struct RamfluxAuraApp: App {
    @StateObject private var sessionState = SessionStateManager()

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environmentObject(sessionState)
                .onAppear {
                    sessionState.initialize()
                }
        }
    }
}
