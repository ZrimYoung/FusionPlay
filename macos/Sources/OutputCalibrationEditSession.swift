/// Each editor instance has a fixed output identity. A control may deliver its
/// binding before its begin callback, but a canceled gesture can never restart
/// itself by delivering more values. A fresh begin is required after invalidation.
struct OutputCalibrationEditSession: Equatable {
    private(set) var outputID: String?
    private(set) var invalidated = false
    var isActive: Bool { outputID != nil }

    @discardableResult
    mutating func begin(outputID: String, currentOutputID: String, available: Bool) -> Bool {
        guard available, !outputID.isEmpty, outputID == currentOutputID else {
            invalidate()
            return false
        }
        self.outputID = outputID
        invalidated = false
        return true
    }

    mutating func acceptsWrite(outputID: String, currentOutputID: String, available: Bool) -> Bool {
        guard available, !outputID.isEmpty, outputID == currentOutputID else {
            invalidate()
            return false
        }
        if self.outputID == nil {
            self.outputID = outputID
            invalidated = false
        }
        return canCommit(outputID: outputID, currentOutputID: currentOutputID, available: available)
    }

    func canCommit(outputID: String, currentOutputID: String, available: Bool) -> Bool {
        available && !invalidated && !outputID.isEmpty
            && self.outputID == outputID && outputID == currentOutputID
    }

    mutating func finish(outputID: String, currentOutputID: String, available: Bool) -> String? {
        let accepted = canCommit(outputID: outputID, currentOutputID: currentOutputID, available: available)
        defer { cancel() }
        return accepted ? outputID : nil
    }

    mutating func invalidate() {
        if isActive { invalidated = true }
    }

    mutating func cancel() {
        outputID = nil
        invalidated = false
    }
}
