import XCTest

/// A renamed worker keeps its place in the share sheet (2026-11-06: `workflows`
/// became `contoso` and a phone kept addressing the old name).
final class WorkerRenameTests: XCTestCase {
    private var suite: String!
    private var store: UserDefaults!

    override func setUp() {
        suite = "worker-rename-\(UUID().uuidString)"
        store = UserDefaults(suiteName: suite)
    }
    override func tearDown() { store.removePersistentDomain(forName: suite) }

    func testTheLastWorkerAndShareCountsMoveToTheNewName() {
        store.set("workflows", forKey: AmuxStore.lastWorkerKey)
        store.set(["workflows": 3, "contoso": 1, "fabrikam": 2], forKey: AmuxStore.shareCountsKey)
        store.set(["workflows": 200.0, "contoso": 100.0], forKey: AmuxStore.shareLastKey)

        let moved = AmuxStore.applyRenames(["workflows": "contoso"], in: store)

        XCTAssertEqual(moved, 2)
        XCTAssertEqual(store.string(forKey: AmuxStore.lastWorkerKey), "contoso")
        XCTAssertEqual(store.dictionary(forKey: AmuxStore.shareCountsKey) as? [String: Int],
                       ["contoso": 4, "fabrikam": 2])
        XCTAssertEqual(store.dictionary(forKey: AmuxStore.shareLastKey) as? [String: Double],
                       ["contoso": 200.0])
    }

    func testNamesThatWereNotRenamedAreLeftAlone() {
        store.set("fabrikam", forKey: AmuxStore.lastWorkerKey)
        store.set(["fabrikam": 2], forKey: AmuxStore.shareCountsKey)

        XCTAssertEqual(AmuxStore.applyRenames(["workflows": "contoso"], in: store), 0)
        XCTAssertEqual(store.string(forKey: AmuxStore.lastWorkerKey), "fabrikam")
        XCTAssertEqual(store.dictionary(forKey: AmuxStore.shareCountsKey) as? [String: Int], ["fabrikam": 2])
    }
}
