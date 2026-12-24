import AppKit
import SwiftUI

struct SyncAdjustmentControl: View {
    @ObservedObject var model: ReceiverModel
    var body: some View {
        // Output changes create a new native editor. Late callbacks from its
        // predecessor retain the old ID and are rejected before binding writes.
        SyncAdjustmentEditor(model: model, outputID: model.syncAdjustmentOutputID)
            .id(model.syncAdjustmentOutputID)
    }
}

private struct SyncAdjustmentEditor: View {
    @ObservedObject var model: ReceiverModel
    let outputID: String
    @Environment(\.appTypography) private var typography
    @AppStorage("appLanguage") private var language = "zh-Hans"
    @State private var input = "0"
    @State private var invalidInput = false
    @State private var mounted = false
    @State private var sliderSession = OutputCalibrationEditSession()
    @State private var textSession = OutputCalibrationEditSession()
    @FocusState private var editingValue: Bool
    private var canEdit: Bool {
        mounted && model.syncAdjustmentAvailable && model.syncAdjustmentOutputID == outputID
    }
    private var sliderValue: Binding<Double> {
        Binding(get: { model.syncAdjustment }, set: { value in
            guard sliderSession.acceptsWrite(outputID: outputID,
                    currentOutputID: model.syncAdjustmentOutputID, available: canEdit) else { return }
            model.syncAdjustment = value
        })
    }
    private var textValue: Binding<String> {
        Binding(get: { input }, set: { value in
            guard textSession.acceptsWrite(outputID: outputID,
                    currentOutputID: model.syncAdjustmentOutputID, available: canEdit) else { return }
            input = value
        })
    }
    var body: some View {
        VStack(spacing: 12) {
            HStack {
                Text(L("输出设备"))
                Spacer()
                Text(model.syncAdjustmentOutputName.isEmpty ? L("尚未输出") : model.syncAdjustmentOutputName)
                    .foregroundStyle(.secondary).lineLimit(2).multilineTextAlignment(.trailing)
            }.accessibilityIdentifier("settings.sync.output")
            HStack {
                Text(L("播放时间偏移"))
                Spacer()
                TextField("", text: textValue, prompt: Text("0"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder).multilineTextAlignment(.trailing)
                    .monospacedDigit().frame(width: 76)
                    .focused($editingValue).onSubmit { commitInput(ending: false) }
                    .accessibilityLabel(L("播放时间偏移"))
                    .disabled(!canEdit)
                Text("ms").foregroundStyle(.secondary)
            }
            HStack(spacing: 12) {
                Button { adjust(by: -10) } label: {
                    Image(systemName: "minus").font(.system(size: 13)).frame(width: 24, height: 24)
                }.disabled(!canEdit || model.syncAdjustment <= -500)
                    .help(L("提前 10 ms")).accessibilityLabel(L("提前 10 ms"))
                Slider(value: sliderValue, in: -500...500, onEditingChanged: sliderEditingChanged)
                    .labelsHidden().frame(maxWidth: .infinity)
                    .accessibilityLabel(L("播放时间偏移")).disabled(!canEdit)
                    .accessibilityAdjustableAction { direction in
                        switch direction {
                        case .increment: adjust(by: 10)
                        case .decrement: adjust(by: -10)
                        @unknown default: break
                        }
                    }
                Button { adjust(by: 10) } label: {
                    Image(systemName: "plus").font(.system(size: 13)).frame(width: 24, height: 24)
                }.disabled(!canEdit || model.syncAdjustment >= 500)
                    .help(L("延后 10 ms")).accessibilityLabel(L("延后 10 ms"))
            }.buttonStyle(.borderless)
            HStack {
                Text(L("提前")).font(typography.font(size: NSFont.preferredFont(forTextStyle: .caption1).pointSize))
                Spacer()
                Button(L("恢复默认")) { apply(0) }
                    .disabled(!canEdit || model.syncAdjustment == 0)
                Spacer()
                Text(L("延后")).font(typography.font(size: NSFont.preferredFont(forTextStyle: .caption1).pointSize))
            }
            Text(L("负值提前，正值延后。输入后回车确认；加减按钮每次调整 10 ms。"))
                .font(typography.font(size: NSFont.preferredFont(forTextStyle: .caption1).pointSize)).foregroundStyle(.secondary).frame(maxWidth: .infinity, alignment: .leading)
            Text(L("每个声音输出分别保存。切换设备后，先应用声音输出，再调整偏移。"))
                .font(typography.font(size: NSFont.preferredFont(forTextStyle: .caption1).pointSize)).foregroundStyle(.secondary).frame(maxWidth: .infinity, alignment: .leading)
            if invalidInput {
                Text(L("请输入 −500 到 500 之间的整数。"))
                    .font(typography.font(size: NSFont.preferredFont(forTextStyle: .caption1).pointSize)).foregroundStyle(.red).frame(maxWidth: .infinity, alignment: .leading)
            }
        }.frame(maxWidth: .infinity)
            .onAppear { mounted = true; refreshInput() }
            .onDisappear {
                mounted = false
                sliderSession.invalidate()
                textSession.invalidate()
            }
            .onChange(of: model.syncAdjustment) { _, _ in if !editingValue { refreshInput() } }
            .onChange(of: model.syncAdjustmentAvailable) { _, available in
                if !available {
                    sliderSession.invalidate(); textSession.invalidate()
                    editingValue = false; refreshInput()
                }
            }
            .onChange(of: editingValue) { _, focused in
                if focused {
                    textSession.begin(outputID: outputID,
                        currentOutputID: model.syncAdjustmentOutputID, available: canEdit)
                } else { commitInput(ending: true) }
            }
    }
    private func refreshInput() {
        input = String(Int(model.syncAdjustment.rounded())); invalidInput = false
    }
    private func sliderEditingChanged(_ editing: Bool) {
        if editing {
            sliderSession.begin(outputID: outputID,
                currentOutputID: model.syncAdjustmentOutputID, available: canEdit)
            return
        }
        guard let capturedID = sliderSession.finish(outputID: outputID,
            currentOutputID: model.syncAdjustmentOutputID, available: canEdit) else { return }
        model.syncAdjustment = model.syncAdjustment.rounded()
        refreshInput()
        model.saveSyncAdjustment(expectedOutputID: capturedID)
    }
    private func commitInput(ending: Bool) {
        guard textSession.isActive else { return }
        guard textSession.canCommit(outputID: outputID,
            currentOutputID: model.syncAdjustmentOutputID, available: canEdit) else {
            textSession.cancel(); refreshInput(); return
        }
        guard let value = Int(input.trimmingCharacters(in: .whitespacesAndNewlines)),
              (-500...500).contains(value) else {
            invalidInput = true
            if ending { textSession.cancel() }
            return
        }
        guard let capturedID = textSession.finish(outputID: outputID,
            currentOutputID: model.syncAdjustmentOutputID, available: canEdit) else { return }
        apply(value, expectedOutputID: capturedID)
    }
    private func adjust(by step: Int) {
        apply(min(500, max(-500, Int(model.syncAdjustment.rounded()) + step)))
    }
    private func apply(_ value: Int, expectedOutputID: String? = nil) {
        let expected = expectedOutputID ?? outputID
        guard canEdit, expected == outputID else { return }
        let changed = model.syncAdjustment != Double(value)
        model.syncAdjustment = Double(value)
        refreshInput(); editingValue = false
        if changed { model.saveSyncAdjustment(expectedOutputID: expected) }
    }
}
