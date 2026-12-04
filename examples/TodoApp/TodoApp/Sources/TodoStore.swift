import Foundation
import Observation

struct Todo: Identifiable, Equatable {
    let id = UUID()
    var title: String
    var isDone = false
}

@Observable
final class TodoStore {
    private(set) var todos: [Todo] = []

    var remaining: Int {
        todos.filter { !$0.isDone }.count
    }

    func add(_ title: String) {
        let trimmed = title.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty else { return }
        todos.append(Todo(title: trimmed))
    }

    func toggle(_ todo: Todo) {
        guard let index = todos.firstIndex(of: todo) else { return }
        todos[index].isDone.toggle()
    }

    func remove(_ todo: Todo) {
        todos.removeAll { $0.id == todo.id }
    }
}
