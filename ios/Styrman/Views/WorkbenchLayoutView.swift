import SwiftUI
import UIKit

/// The only layout switch in the classic root. Compact iPad and every phone
/// always retain the classic navigation, even with the preference enabled.
struct SessionLayoutView: View {
    @AppStorage(WorkbenchLayout.key) private var layout = WorkbenchLayout.classic
    @Environment(\.horizontalSizeClass) private var width

    static var desktop: Bool {
        #if targetEnvironment(macCatalyst)
        true
        #else
        UIDevice.current.userInterfaceIdiom == .pad
        #endif
    }

    var body: some View {
        if layout == .workbench && Self.desktop && (width == .regular || Self.isCatalyst) {
            WorkbenchView().environment(\.inWorkbench, true)
        } else {
            SessionListView()
        }
    }

    private static var isCatalyst: Bool {
        #if targetEnvironment(macCatalyst)
        true
        #else
        false
        #endif
    }
}

struct WorkbenchLayoutSetting: View {
    @AppStorage(WorkbenchLayout.key) private var layout = WorkbenchLayout.classic
    var body: some View {
        if SessionLayoutView.desktop {
            Section {
                Picker("Layout", selection: $layout) {
                    ForEach(WorkbenchLayout.allCases) { Text($0.rawValue).tag($0) }
                }
            } footer: {
                Text("Workbench is an experimental desktop layout. Compact windows use Classic.")
            }
        }
    }
}
