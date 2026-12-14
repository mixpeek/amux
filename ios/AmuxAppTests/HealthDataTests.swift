import XCTest
import HealthKit

/// Apple Health's upload shape (AMUX-8650): the shipping conversion, on
/// samples built in memory, so it needs no Health permission.
final class HealthDataTests: XCTestCase {
    func testAStepSampleUploadsItsCountWithItsOwnId() throws {
        let start = Date(timeIntervalSince1970: 1_797_000_000)
        let s = HKQuantitySample(type: HKQuantityType(.stepCount), quantity: HKQuantity(unit: .count(), doubleValue: 1234),
                                 start: start, end: start.addingTimeInterval(600))
        let u = try XCTUnwrap(HealthConvert.upload(s))
        XCTAssertEqual(u.id, s.uuid.uuidString)
        XCTAssertEqual(u.kind, "quantity")
        XCTAssertEqual(u.type, "HKQuantityTypeIdentifierStepCount")
        XCTAssertEqual(u.value, 1234)
        XCTAssertEqual(u.unit, "count")
        XCTAssertEqual(u.start, 1_797_000_000)
        XCTAssertEqual(u.end, 1_797_000_600)
    }

    func testHeartRateGoesInBeatsPerMinute() throws {
        let t = Date()
        let s = HKQuantitySample(type: HKQuantityType(.heartRate),
                                 quantity: HKQuantity(unit: HKUnit.count().unitDivided(by: .second()), doubleValue: 1),
                                 start: t, end: t)
        let u = try XCTUnwrap(HealthConvert.upload(s))
        XCTAssertEqual(u.value ?? 0, 60, accuracy: 0.0001, "1 beat a second is 60 a minute")
        XCTAssertEqual(u.unit, "count/min")
    }

    func testSleepIsACategoryWithItsStage() throws {
        let t = Date()
        let s = HKCategorySample(type: HKCategoryType(.sleepAnalysis), value: HKCategoryValueSleepAnalysis.asleepDeep.rawValue,
                                 start: t, end: t.addingTimeInterval(3600))
        let u = try XCTUnwrap(HealthConvert.upload(s))
        XCTAssertEqual(u.kind, "category")
        XCTAssertEqual(u.value, Double(HKCategoryValueSleepAnalysis.asleepDeep.rawValue))
    }

    func testATypeOutsideTheCatalogIsNotSent() {
        let t = Date()
        let s = HKQuantitySample(type: HKQuantityType(.bodyTemperature), quantity: HKQuantity(unit: .degreeCelsius(), doubleValue: 37),
                                 start: t, end: t)
        XCTAssertNil(HealthConvert.upload(s))
    }

    func testTheCatalogReadsWhatTheSettingsTextPromises() {
        let ids = Set(HealthCatalog.sampleTypes.map(\.identifier))
        for want in ["HKQuantityTypeIdentifierStepCount", "HKQuantityTypeIdentifierHeartRate", "HKCategoryTypeIdentifierSleepAnalysis",
                     "HKWorkoutTypeIdentifier", "HKQuantityTypeIdentifierBodyMass", "HKQuantityTypeIdentifierDietaryProtein"] {
            XCTAssertTrue(ids.contains(want), want)
        }
    }

    func testBackoffDoublesToHalfAnHour() {
        XCTAssertEqual(HealthRules.backoff(failures: 0), 0)
        XCTAssertEqual(HealthRules.backoff(failures: 1), 30)
        XCTAssertEqual(HealthRules.backoff(failures: 2), 60)
        XCTAssertEqual(HealthRules.backoff(failures: 20), 1800)
    }
}
