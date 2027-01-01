// Turns speech into text for cockpit's prompt box with the models that macOS keeps on the Mac.
// Nothing leaves the Mac: only `load` uses the network, for a model from Apple. It reads no
// microphone, so macOS asks for no permission.
//
//   cockpit-speech languages             what there is, as JSON
//   cockpit-speech load LANGUAGE         has macOS fetch the model of a language
//   cockpit-speech transcribe LANGUAGE   samples on stdin (16 kHz, mono, 16 bit, little
//                                        endian), {"text": ...} on stdout
//
// What goes wrong is one sentence on stderr and exit code 1, or 2 for a wrong call.

import AVFoundation
import Foundation
import Speech

struct Problem: Error {
    let text: String
    init(_ text: String) { self.text = text }
}

struct Language: Encodable {
    let id: String
    let name: String
    let installed: Bool
}

struct Spoken: Encodable {
    let text: String
}

func tag(_ locale: Locale) -> String { locale.identifier(.bcp47) }

func answer(_ value: some Encodable) throws {
    FileHandle.standardOutput.write(try JSONEncoder().encode(value))
}

func languages() async -> [Language] {
    guard SpeechTranscriber.isAvailable else { return [] }
    let installed = Set(await SpeechTranscriber.installedLocales.map(tag))
    let english = Locale(identifier: "en_US")
    return await SpeechTranscriber.supportedLocales.map { locale in
        let id = tag(locale)
        let name = english.localizedString(forIdentifier: locale.identifier) ?? id
        return Language(id: id, name: name, installed: installed.contains(id))
    }
}

/// Only what `languages` has: for others macOS would take one that is close.
func transcriber(_ id: String) async throws -> SpeechTranscriber {
    guard SpeechTranscriber.isAvailable else {
        throw Problem("This Mac cannot turn speech into text.")
    }
    let known = await SpeechTranscriber.supportedLocales.first { tag($0) == id }
    guard let known else { throw Problem("macOS does not know this language.") }
    return SpeechTranscriber(locale: known, preset: .transcription)
}

func load(_ id: String) async throws {
    let transcriber = try await transcriber(id)
    // An app may hold a few languages only, and macOS can refuse one more. The oldest goes;
    // its model stays on the Mac as long as macOS likes.
    let held = await AssetInventory.reservedLocales
    if !held.contains(where: { tag($0) == id }), held.count >= AssetInventory.maximumReservedLocales,
        let oldest = held.first
    {
        await AssetInventory.release(reservedLocale: oldest)
    }
    // None if it is there already.
    if let request = try await AssetInventory.assetInstallationRequest(supporting: [transcriber]) {
        try await request.downloadAndInstall()
    }
}

func transcribe(_ id: String) async throws -> String {
    let transcriber = try await transcriber(id)
    guard await SpeechTranscriber.installedLocales.contains(where: { tag($0) == id }) else {
        throw Problem("The model of this language is not on the Mac yet.")
    }
    let samples = try FileHandle.standardInput.readToEnd() ?? Data()
    // Without any, the results would never end.
    if samples.count < 2 { return "" }
    guard let format = AVAudioFormat(
        commonFormat: .pcmFormatInt16, sampleRate: 16_000, channels: 1, interleaved: true)
    else { throw Problem("This Mac cannot read the recording.") }
    guard await transcriber.availableCompatibleAudioFormats.contains(format) else {
        throw Problem("This version of macOS wants another kind of recording.")
    }
    let analyzer = SpeechAnalyzer(modules: [transcriber])
    async let text = transcriber.results.reduce(into: "") { $0 += String($1.text.characters) }
    let input = AsyncStream<AnalyzerInput> { stream in
        // By the second, as from a microphone.
        for start in stride(from: 0, to: samples.count - 1, by: 32_000) {
            let part = samples[start..<min(start + 32_000, samples.count)]
            let frames = AVAudioFrameCount(part.count / 2)
            guard let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: frames),
                let channel = buffer.int16ChannelData
            else { break }
            part.copyBytes(to: UnsafeMutableRawBufferPointer(start: channel[0], count: Int(frames) * 2))
            buffer.frameLength = frames
            stream.yield(AnalyzerInput(buffer: buffer))
        }
        stream.finish()
    }
    if let end = try await analyzer.analyzeSequence(input) {
        try await analyzer.finalizeAndFinish(through: end)
    } else {
        await analyzer.cancelAndFinishNow()
    }
    return try await text.trimmingCharacters(in: .whitespacesAndNewlines)
}

@main
struct Main {
    static func main() async {
        let words = Array(CommandLine.arguments.dropFirst())
        do {
            switch (words.first, words.count) {
            case ("languages", 1): try answer(await languages())
            case ("load", 2): try await load(words[1])
            case ("transcribe", 2): try answer(Spoken(text: try await transcribe(words[1])))
            default:
                fail("usage: cockpit-speech languages | load LANGUAGE | transcribe LANGUAGE", 2)
            }
        } catch let problem as Problem {
            fail(problem.text, 1)
        } catch {
            fail(error.localizedDescription, 1)
        }
    }

    static func fail(_ text: String, _ code: Int32) -> Never {
        FileHandle.standardError.write(Data((text + "\n").utf8))
        exit(code)
    }
}
