import Foundation
import HealthKit

/// Apple Health data: the pure parts (AMUX-8650, docs/design/health-data.md).
///
/// The app READS HealthKit and uploads every sample, unchanged, to the owner's
/// own amux server (`/api/healthkit/samples`), the way location history
/// uploads. Kept apart from the syncer so the unit tests drive the shipping
/// conversion.

/// One sample in the server's ingest shape. `id` is HealthKit's own UUID, so a
/// retried upload is a no-op on the server.
struct HealthUpload: Codable, Equatable, Identifiable {
    var id: String
    var kind: String          // quantity | category | workout
    var type: String          // HealthKit identifier
    var start: Double
    var end: Double
    var value: Double?
    var unit: String?
    var source: String?
    var source_bundle: String?
    var device_name: String?
    var metadata: [String: String]?
}

/// A sample deleted in Health, sent so the server drops it too.
struct HealthDeletion: Codable, Equatable, Identifiable {
    var id: String
}

/// What the app reads. Each quantity type has the unit its values are sent in.
enum HealthCatalog {
    static let quantities: [(HKQuantityTypeIdentifier, HKUnit)] = [
        (.stepCount, .count()),
        (.distanceWalkingRunning, .meter()),
        (.distanceCycling, .meter()),
        (.flightsClimbed, .count()),
        (.activeEnergyBurned, .kilocalorie()),
        (.basalEnergyBurned, .kilocalorie()),
        (.appleExerciseTime, .minute()),
        (.heartRate, HKUnit.count().unitDivided(by: .minute())),
        (.restingHeartRate, HKUnit.count().unitDivided(by: .minute())),
        (.walkingHeartRateAverage, HKUnit.count().unitDivided(by: .minute())),
        (.heartRateVariabilitySDNN, .secondUnit(with: .milli)),
        (.vo2Max, HKUnit(from: "ml/kg*min")),
        (.oxygenSaturation, .percent()),
        (.respiratoryRate, HKUnit.count().unitDivided(by: .minute())),
        (.bodyMass, .gramUnit(with: .kilo)),
        (.bodyFatPercentage, .percent()),
        (.leanBodyMass, .gramUnit(with: .kilo)),
        (.bodyMassIndex, .count()),
        (.dietaryEnergyConsumed, .kilocalorie()),
        (.dietaryProtein, .gram()),
        (.dietaryCarbohydrates, .gram()),
        (.dietaryFatTotal, .gram()),
        (.dietaryWater, .liter()),
    ]
    static let categories: [HKCategoryTypeIdentifier] = [.sleepAnalysis, .mindfulSession]

    /// Every type to read, workouts included.
    static var readTypes: Set<HKObjectType> {
        var s = Set<HKObjectType>(quantities.compactMap { HKObjectType.quantityType(forIdentifier: $0.0) })
        for c in categories { if let t = HKObjectType.categoryType(forIdentifier: c) { s.insert(t) } }
        s.insert(HKObjectType.workoutType())
        return s
    }

    /// Every sample type, in a fixed order (one anchored query each).
    static var sampleTypes: [HKSampleType] {
        quantities.compactMap { HKObjectType.quantityType(forIdentifier: $0.0) }
            + categories.compactMap { HKObjectType.categoryType(forIdentifier: $0) }
            + [HKObjectType.workoutType()]
    }

    static func unit(for type: HKQuantityType) -> HKUnit? {
        quantities.first { $0.0.rawValue == type.identifier }?.1
    }
}

enum HealthConvert {
    /// A HealthKit sample in the upload shape, or nil for a type the app does
    /// not read. Values go in the catalog's unit; metadata as strings.
    static func upload(_ sample: HKSample) -> HealthUpload? {
        var out = HealthUpload(id: sample.uuid.uuidString, kind: "", type: sample.sampleType.identifier,
                               start: sample.startDate.timeIntervalSince1970, end: sample.endDate.timeIntervalSince1970,
                               value: nil, unit: nil,
                               source: sample.sourceRevision.source.name,
                               source_bundle: sample.sourceRevision.source.bundleIdentifier,
                               device_name: sample.device?.name, metadata: strings(sample.metadata))
        if let q = sample as? HKQuantitySample {
            guard let unit = HealthCatalog.unit(for: q.quantityType), q.quantity.is(compatibleWith: unit) else { return nil }
            out.kind = "quantity"
            out.value = q.quantity.doubleValue(for: unit)
            out.unit = unit.unitString
        } else if let w = sample as? HKWorkout {
            out.kind = "workout"
            out.value = w.duration
            out.unit = "s"
            var m = out.metadata ?? [:]
            m["activity_type"] = String(w.workoutActivityType.rawValue)
            if let e = w.statistics(for: HKQuantityType(.activeEnergyBurned))?.sumQuantity() {
                m["active_kcal"] = String(e.doubleValue(for: .kilocalorie()))
            }
            if let d = w.statistics(for: HKQuantityType(.distanceWalkingRunning))?.sumQuantity() {
                m["distance_m"] = String(d.doubleValue(for: .meter()))
            }
            out.metadata = m
        } else if let c = sample as? HKCategorySample {
            out.kind = "category"
            out.value = Double(c.value)
        } else {
            return nil
        }
        return out
    }

    static func strings(_ meta: [String: Any]?) -> [String: String]? {
        guard let meta, !meta.isEmpty else { return nil }
        var out: [String: String] = [:]
        for (k, v) in meta {
            switch v {
            case let d as Date: out[k] = String(d.timeIntervalSince1970)
            case let q as HKQuantity: out[k] = q.description
            default: out[k] = String(describing: v)
            }
        }
        return out
    }
}

enum HealthRules {
    /// Samples per upload request.
    static let batchSize = 1000
    /// How far back the first sync reads.
    static let firstSyncDays: Double = 365
    /// Wait after a failed upload, doubling to 30 minutes.
    static func backoff(failures: Int) -> Double {
        guard failures > 0 else { return 0 }
        return min(1800, 30 * pow(2, Double(failures - 1)))
    }
}
