import SwiftUI

struct PinProjectButton: View {
    let path: String?
    let connection: DaemonConnection

    var body: some View {
        if let path, connection.projectsSupported, connection.state == .connected {
            Button {
                connection.editProjects(.addProject(path: path))
            } label: {
                Label("Pin as project", systemImage: "pin")
            }
        }
    }
}

struct ProjectMenu: View {
    let item: MachineProject
    let rename: () -> Void
    let start: () -> Void

    var body: some View {
        Button("New session here", action: start)
        Button("Rename…", action: rename)
        Button("Remove", role: .destructive) {
            item.connection.editProjects(.removeProject(id: item.project.id))
        }
    }
}

private struct RenameProject: ViewModifier {
    @Binding var item: MachineProject?
    @State private var name = ""

    func body(content: Content) -> some View {
        content
            .onChange(of: item?.id) { _, _ in name = item?.project.name ?? "" }
            .alert("Rename project", isPresented: Binding(
                get: { item != nil }, set: { if !$0 { item = nil } }
            ), presenting: item) { project in
                TextField("Name", text: $name)
                Button("Rename") {
                    project.connection.editProjects(.renameProject(id: project.project.id, name: name))
                }
                .disabled(name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                Button("Cancel", role: .cancel) {}
            }
    }
}

extension View {
    func renameProject(_ item: Binding<MachineProject?>) -> some View {
        modifier(RenameProject(item: item))
    }
}

extension View {
    func projectErrors(on connections: [DaemonConnection]) -> some View {
        let connection = connections.first { $0.projectError != nil }
        return alert("Projects", isPresented: Binding(
            get: { connection?.projectError != nil },
            set: { if !$0 { connection?.projectError = nil } }
        )) {
            Button("OK") { connection?.projectError = nil }
        } message: {
            Text(connection?.projectError ?? "")
        }
    }
}
