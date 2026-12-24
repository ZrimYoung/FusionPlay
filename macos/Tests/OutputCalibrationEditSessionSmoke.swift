import Foundation

@main
struct OutputCalibrationEditSessionSmoke {
    static func main() {
        var checks = 0
        func require(_ condition: @autoclosure () -> Bool, _ message: String) {
            checks += 1
            precondition(condition(), message)
        }
        var slider = OutputCalibrationEditSession()
        require(slider.begin(outputID: "a", currentOutputID: "a", available: true), "A starts editing")
        require(slider.acceptsWrite(outputID: "a", currentOutputID: "a", available: true), "A may change its own draft")
        var newOutputValue = 75.0
        if slider.acceptsWrite(outputID: "a", currentOutputID: "b", available: true) { newOutputValue = -240 }
        require(newOutputValue == 75, "A's late binding must not change B's UI value")
        require(slider.finish(outputID: "a", currentOutputID: "b", available: true) == nil, "A's end must not save to B")

        var returning = OutputCalibrationEditSession()
        returning.begin(outputID: "a", currentOutputID: "a", available: true)
        require(!returning.acceptsWrite(outputID: "a", currentOutputID: "b", available: true), "A→B invalidates")
        require(!returning.acceptsWrite(outputID: "a", currentOutputID: "a", available: true), "A→B→A must not revive an old gesture")
        require(returning.finish(outputID: "a", currentOutputID: "a", available: true) == nil, "Canceled return does not save")
        require(returning.begin(outputID: "a", currentOutputID: "a", available: true), "A fresh begin is valid")
        require(returning.finish(outputID: "a", currentOutputID: "a", available: true) == "a", "New gesture retains its ID")

        var numeric = OutputCalibrationEditSession()
        numeric.begin(outputID: "a", currentOutputID: "a", available: true)
        numeric.invalidate()
        require(!numeric.canCommit(outputID: "a", currentOutputID: "b", available: true), "Blurred old text is discarded")
        require(numeric.finish(outputID: "a", currentOutputID: "b", available: true) == nil, "Old focus loss never commits B")

        var unavailable = OutputCalibrationEditSession()
        unavailable.begin(outputID: "a", currentOutputID: "a", available: true)
        require(!unavailable.acceptsWrite(outputID: "a", currentOutputID: "a", available: false), "Unapplied output draft disables binding")
        require(!unavailable.acceptsWrite(outputID: "a", currentOutputID: "a", available: true), "Late tail cannot self-restart")
        require(unavailable.begin(outputID: "a", currentOutputID: "a", available: true), "A new enabled gesture may restart")
        require(unavailable.finish(outputID: "a", currentOutputID: "a", available: true) == "a", "Restart captures original ID")

        var earlyBinding = OutputCalibrationEditSession()
        require(earlyBinding.acceptsWrite(outputID: "a", currentOutputID: "a", available: true), "Native binding may arrive before begin")
        require(earlyBinding.outputID == "a", "First binding captures only its editor ID")
        require(earlyBinding.finish(outputID: "a", currentOutputID: "a", available: true) == "a", "Early binding still has a stable commit target")

        var oldEditor = OutputCalibrationEditSession()
        var newEditor = OutputCalibrationEditSession()
        oldEditor.begin(outputID: "a", currentOutputID: "a", available: true)
        newEditor.begin(outputID: "b", currentOutputID: "b", available: true)
        require(oldEditor.finish(outputID: "a", currentOutputID: "b", available: true) == nil, "An old editor finishes only its own state")
        require(newEditor.acceptsWrite(outputID: "b", currentOutputID: "b", available: true), "New editor survives old callback")
        require(newEditor.finish(outputID: "b", currentOutputID: "b", available: true) == "b", "New editor commits B")
        require(!OutputCalibrationEditSession().canCommit(outputID: "", currentOutputID: "", available: true), "Empty IDs never commit")
        print("PASS: \(checks) output-scoped edit checks; stale slider/text events, route reversals, unavailable drafts and early bindings")
    }
}
