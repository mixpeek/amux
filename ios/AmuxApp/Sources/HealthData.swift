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

/// What the app reads: everything HealthKit offers a third-party app as samples
/// (owner, 2026-12-17: "pull anything from my health data"). Not here: clinical
/// records (their own entitlement), workout routes and heartbeat series (they
/// hang off other samples), and the fixed facts such as birth date.
enum HealthCatalog {
    /// Every quantity type HealthKit lets an app read (iOS 26 SDK), by the unit
    /// its values are sent in. Named rather than written as constants: HealthKit
    /// answers nil for a type this iOS does not have, so an older iPhone reads
    /// what it has with no version check.
    static let quantityNames: [(unit: String, types: String)] = [
        ("degC", """
            AppleSleepingWristTemperature WaterTemperature BasalBodyTemperature BodyTemperature
            """),
        ("%", """
            BodyFatPercentage AtrialFibrillationBurden PeripheralPerfusionIndex AppleWalkingSteadiness
            WalkingAsymmetryPercentage WalkingDoubleSupportPercentage BloodAlcoholContent OxygenSaturation
            """),
        ("kg", """
            BodyMass LeanBodyMass
            """),
        ("count", """
            BodyMassIndex FlightsClimbed NikeFuel PushCount StepCount SwimmingStrokeCount
            NumberOfAlcoholicBeverages NumberOfTimesFallen UVExposure AppleSleepingBreathingDisturbances
            InhalerUsage
            """),
        ("S", """
            ElectrodermalActivity
            """),
        ("m", """
            Height WaistCircumference DistanceCrossCountrySkiing DistanceCycling DistanceDownhillSnowSports
            DistancePaddleSports DistanceRowing DistanceSkatingSports DistanceSwimming DistanceWalkingRunning
            DistanceWheelchair UnderwaterDepth RunningStrideLength SixMinuteWalkTestDistance WalkingStepLength
            """),
        ("kcal", """
            ActiveEnergyBurned BasalEnergyBurned DietaryEnergyConsumed
            """),
        ("min", """
            AppleExerciseTime AppleMoveTime AppleStandTime TimeInDaylight
            """),
        ("m/s", """
            CrossCountrySkiingSpeed CyclingSpeed PaddleSportsSpeed RowingSpeed RunningSpeed StairAscentSpeed
            StairDescentSpeed WalkingSpeed
            """),
        ("count/min", """
            CyclingCadence HeartRate HeartRateRecoveryOneMinute RestingHeartRate WalkingHeartRateAverage
            RespiratoryRate
            """),
        ("W", """
            CyclingFunctionalThresholdPower CyclingPower RunningPower
            """),
        ("appleEffortScore", """
            EstimatedWorkoutEffortScore WorkoutEffortScore
            """),
        ("kcal/(kg*hr)", """
            PhysicalEffort
            """),
        ("dBASPL", """
            EnvironmentalAudioExposure EnvironmentalSoundReduction HeadphoneAudioExposure
            """),
        ("ms", """
            HeartRateVariabilitySDNN RunningGroundContactTime
            """),
        ("ml/kg*min", """
            VO2Max
            """),
        ("cm", """
            RunningVerticalOscillation
            """),
        ("g", """
            DietaryBiotin DietaryCaffeine DietaryCalcium DietaryCarbohydrates DietaryChloride
            DietaryCholesterol DietaryChromium DietaryCopper DietaryFatMonounsaturated
            DietaryFatPolyunsaturated DietaryFatSaturated DietaryFatTotal DietaryFiber DietaryFolate
            DietaryIodine DietaryIron DietaryMagnesium DietaryManganese DietaryMolybdenum DietaryNiacin
            DietaryPantothenicAcid DietaryPhosphorus DietaryPotassium DietaryProtein DietaryRiboflavin
            DietarySelenium DietarySodium DietarySugar DietaryThiamin DietaryVitaminA DietaryVitaminB12
            DietaryVitaminB6 DietaryVitaminC DietaryVitaminD DietaryVitaminE DietaryVitaminK DietaryZinc
            """),
        ("L", """
            DietaryWater ForcedExpiratoryVolume1 ForcedVitalCapacity
            """),
        ("mmHg", """
            BloodPressureDiastolic BloodPressureSystolic
            """),
        ("IU", """
            InsulinDelivery
            """),
        ("L/min", """
            PeakExpiratoryFlowRate
            """),
        ("mg/dL", """
            BloodGlucose
            """),
    ]
    /// Every category type: sleep, mindfulness, heart and hearing events, cycle
    /// tracking and symptoms.
    static let categoryNames = """
        AppleStandHour EnvironmentalAudioExposureEvent HeadphoneAudioExposureEvent HighHeartRateEvent
        HypertensionEvent IrregularHeartRhythmEvent LowCardioFitnessEvent LowHeartRateEvent MindfulSession
        AppleWalkingSteadinessEvent HandwashingEvent ToothbrushingEvent BleedingAfterPregnancy
        BleedingDuringPregnancy CervicalMucusQuality Contraceptive InfrequentMenstrualCycles
        IntermenstrualBleeding IrregularMenstrualCycles Lactation MenstrualFlow OvulationTestResult
        PersistentIntermenstrualBleeding Pregnancy PregnancyTestResult ProgesteroneTestResult
        ProlongedMenstrualPeriods SexualActivity SleepApneaEvent SleepAnalysis AbdominalCramps Acne
        AppetiteChanges BladderIncontinence Bloating BreastPain ChestTightnessOrPain Chills Constipation
        Coughing Diarrhea Dizziness DrySkin Fainting Fatigue Fever GeneralizedBodyAche HairLoss Headache
        Heartburn HotFlashes LossOfSmell LossOfTaste LowerBackPain MemoryLapse MoodChanges Nausea NightSweats
        PelvicPain RapidPoundingOrFlutteringHeartbeat RunnyNose ShortnessOfBreath SinusCongestion
        SkippedHeartbeat SleepChanges SoreThroat VaginalDryness Vomiting Wheezing
        """

    private static func words(_ s: String) -> [String] { s.split(whereSeparator: \.isWhitespace).map(String.init) }

    static let quantities: [(type: HKQuantityType, unit: HKUnit)] = quantityNames.flatMap { unit, names in
        // A unit is parsed only once one of its types exists: an iOS without
        // the workout effort score does not know its unit either.
        let types = words(names).compactMap { HKObjectType.quantityType(forIdentifier: .init(rawValue: "HKQuantityTypeIdentifier" + $0)) }
        guard !types.isEmpty else { return [(type: HKQuantityType, unit: HKUnit)]() }
        let u = HKUnit(from: unit)
        return types.map { (type: $0, unit: u) }
    }
    static let categories: [HKCategoryType] = words(categoryNames)
        .compactMap { HKObjectType.categoryType(forIdentifier: .init(rawValue: "HKCategoryTypeIdentifier" + $0)) }
    /// Sample types of their own class: workouts, ECGs and logged moods.
    static let others: [HKSampleType] = {
        var t: [HKSampleType] = [HKObjectType.workoutType(), HKObjectType.electrocardiogramType()]
        if #available(iOS 18.0, *) { t.append(HKObjectType.stateOfMindType()) }
        return t
    }()

    /// Every type to read.
    static var readTypes: Set<HKObjectType> { Set(sampleTypes) }

    /// Every sample type, in a fixed order (one anchored query each).
    static let sampleTypes: [HKSampleType] = quantities.map(\.type) + categories + others

    private static let units = Dictionary(quantities.map { ($0.type.identifier, $0.unit) }, uniquingKeysWith: { a, _ in a })
    static func unit(for type: HKQuantityType) -> HKUnit? { units[type.identifier] }

    /// Types an iPhone and a watch write all day. Their first sync reads a year
    /// (HealthRules.firstSyncDays); every other type is read from the beginning.
    static let constant: Set<String> = Set(words("""
        StepCount DistanceWalkingRunning DistanceCycling FlightsClimbed ActiveEnergyBurned BasalEnergyBurned
        AppleStandTime AppleExerciseTime AppleMoveTime HeartRate RespiratoryRate OxygenSaturation PhysicalEffort
        EnvironmentalAudioExposure HeadphoneAudioExposure EnvironmentalSoundReduction WalkingSpeed WalkingStepLength
        WalkingAsymmetryPercentage WalkingDoubleSupportPercentage RunningSpeed RunningPower RunningStrideLength
        RunningVerticalOscillation RunningGroundContactTime CyclingSpeed CyclingPower CyclingCadence TimeInDaylight
        """).map { "HKQuantityTypeIdentifier" + $0 })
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
        } else if let e = sample as? HKElectrocardiogram {
            // The classification and average rate; the voltage trace stays in Health.
            out.kind = "category"
            out.value = Double(e.classification.rawValue)
            var m = out.metadata ?? [:]
            if let bpm = e.averageHeartRate?.doubleValue(for: HKUnit(from: "count/min")) { m["average_bpm"] = String(bpm) }
            m["symptoms"] = String(e.symptomsStatus.rawValue)
            out.metadata = m
        } else if #available(iOS 18.0, *), let s = sample as? HKStateOfMind {
            out.kind = "category"
            out.value = s.valence
            out.unit = "valence -1 to 1"
            var m = out.metadata ?? [:]
            m["mood_kind"] = s.kind == .dailyMood ? "daily mood" : "momentary emotion"
            m["labels"] = s.labels.map { String($0.rawValue) }.joined(separator: ",")
            m["associations"] = s.associations.map { String($0.rawValue) }.joined(separator: ",")
            out.metadata = m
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
    /// Samples per HealthKit read. A whole history in one query crashed the app.
    static let readPage = 2000
    /// Read no further while this many wait to upload; the anchor holds the place.
    static let pendingCap = 10_000
    /// How far back the first sync reads the types written all day
    /// (HealthCatalog.constant); the rest are read whole.
    static let firstSyncDays: Double = 365
    static func firstSyncStart(_ type: String, now: Date = Date()) -> Date? {
        HealthCatalog.constant.contains(type) ? now.addingTimeInterval(-firstSyncDays * 86_400) : nil
    }
    /// Wait after a failed upload, doubling to 30 minutes.
    static func backoff(failures: Int) -> Double {
        guard failures > 0 else { return 0 }
        return min(1800, 30 * pow(2, Double(failures - 1)))
    }
}
