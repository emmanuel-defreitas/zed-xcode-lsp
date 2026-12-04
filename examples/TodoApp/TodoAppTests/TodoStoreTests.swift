import XCTest
@testable import TodoApp

final class TodoStoreTests: XCTestCase {
    func testAddIgnoresBlankTitles() {
        let store = TodoStore()
        store.add("   ")
        store.add("Buy milk")
        XCTAssertEqual(store.todos.map(\.title), ["Buy milk"])
    }

    func testToggleUpdatesRemaining() {
        let store = TodoStore()
        store.add("Buy milk")
        store.toggle(store.todos[0])
        XCTAssertEqual(store.remaining, 0)
    }

    func testRemove() {
        let store = TodoStore()
        store.add("Buy milk")
        store.remove(store.todos[0])
        XCTAssertTrue(store.todos.isEmpty)
    }
}
