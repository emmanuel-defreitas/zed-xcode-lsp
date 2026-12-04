import SwiftUI
import Inject

struct TodoListView: View {
    @ObserveInjection var inject

    @State private var store = TodoStore()
    @State private var draft = ""

    var body: some View {
        VStack(alignment: .leading) {
            HStack {
                TextField("New todo", text: $draft)
                    .onSubmit(add)
                Button("Add", action: add)
            }
            List(store.todos) { todo in
                HStack {
                    Button {
                        store.toggle(todo)
                    } label: {
                        Image(systemName: todo.isDone ? "checkmark.circle.fill" : "circle")
                    }
                    .buttonStyle(.plain)
                    Text(todo.title)
                        .strikethrough(todo.isDone)
                    Spacer()
                    Button("Delete", role: .destructive) {
                        store.remove(todo)
                    }
                }
            }
            Text("\(store.remaining) remaining")
                .foregroundStyle(.secondary)
        }
        .padding()
        .frame(minWidth: 360, minHeight: 320)
        .enableInjection()
    }

    private func add() {
        store.add(draft)
        draft = ""
    }
}
