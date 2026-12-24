# Changelog

## Unreleased

## 1.4.0 - 2026-12-24

- Join several videos into one. Add clips with the new button beside the timeline zoom or by dropping files onto the timeline, or drop several files on the video at once, and they line up on one timeline in name order. Split the clip under the playhead with X or the scissors button. Drag a clip in the clip lane above the filmstrip to move it, and press its cross or Delete to remove it. Each of these is its own undo step and keeps the timeline zoom. Playback runs straight through the clips, and the export joins them into one file. Trim, speed, effects, crop and the audio tracks apply to the joined video. The export takes the size of the largest clip, and smaller or differently shaped clips are fitted inside it with black bars, which the preview shows too. Adding or removing a clip that changes that size keeps the crop, the redactions and the lens circle on the same part of the picture. Clips with stretched pixels, such as DVD video, keep their shape.
- Quick Effects has a Distortion effect. It reprojects the picture from a fisheye (such as a 180° all-sky camera), a normal camera or a 360 video into a normal view, a panorama, a 360 panorama, a fisheye or a little planet. While its row is open, drag the picture to aim and scroll to zoom. When the effect is switched on, it finds the round picture in the frame on show. Fit lens circle shows the source with a ring to adjust it by hand. Rise moves any view up or down without tilting it, so a little planet can sit low in the frame with more sky above it. Fill stretches a fisheye's picture over the part its lens never saw, up to closing a little planet's black centre to a point. Turn, Rise and Fill snap to 0 while dragged. A sky camera's view can turn all the way down. Outside the lens there is nothing to show, so it stays black. Distortion and Crop cannot be used together. The export matches the preview.
- Normalize brings a clip that starts with silence up to the full level. A quiet clip with three seconds or more of silence at the start came out about 20 dB too quiet.
- Normalized exports have a normal 48 kHz sample rate. MP4 files had 96 kHz, and WAV files had 192 kHz and four times the size.
- The sound after a slow speed ramp stays with the picture. A ramp that started at 0.05x left it more than a second ahead. Inside such a ramp it can still be up to 0.4 seconds off.
- Small crops and very wide exports no longer fail on a hardware encoder. A video under 160 or over 4096 pixels on a side is encoded in software.
- The filmstrip of a long video appears much sooner and uses far less of the processor.
- With a speed ramp, the time label, the fade preview, reversed playback and the size estimate follow the curve.
- Turning the picture in crop mode starts the crop over on the turned picture.
- A turned video follows the window when it is resized.
- Clearing the size target or the bitrate box keeps the last value instead of setting the smallest one.
- Audio previews and preview copies are removed from the temp folder when the app closes. Files left by earlier versions are removed at the next start.

## 1.4.0-beta.2 - 2026-12-24

- With clips of different shapes on one timeline, the crop, the redactions, the text and the Distortion effect sit in the preview where the export puts them. Each clip shows the black bars it is exported with.
- Adding or removing a clip that changes the size of the joined video keeps the crop, the redactions and the lens circle on the same part of the picture.
- Removing the clip that a trim point is in no longer brings back footage that was trimmed off the other clips.
- Clips with stretched pixels, such as DVD video, are no longer squashed when they are joined.
- Splitting, moving or removing a clip keeps the timeline zoom, and playback runs through a split without a stutter.
- Space pauses while the next clip is loading, and the audio tracks no longer repeat a moment at a cut.
- The cross on the last clip works across its whole width. The trim handle covered its right half.
- Each split and each removed clip is its own undo step, however quickly they follow each other.
- Removing the last clip that has sound turns Audio only off, so the video can still be exported.
- Normalize brings a clip that starts with silence up to the full level. A quiet clip with three seconds or more of silence at the start came out about 20 dB too quiet.
- Normalized exports have a normal 48 kHz sample rate. MP4 files had 96 kHz, and WAV files had 192 kHz and four times the size.
- The sound after a slow speed ramp stays with the picture. A ramp that started at 0.05x left it more than a second ahead. Inside such a ramp it can still be up to 0.4 seconds off.
- Small crops and very wide exports no longer fail on a hardware encoder. A video under 160 or over 4096 pixels on a side is encoded in software.
- The filmstrip of a long video appears much sooner and uses far less of the processor.
- With a speed ramp, the time label, the fade preview, reversed playback and the size estimate follow the curve.
- Turning the picture in crop mode starts the crop over on the turned picture, and switching Distortion on leaves crop mode.
- A turned video follows the window when it is resized.
- Clearing the size target or the bitrate box keeps the last value instead of setting the smallest one.
- Audio previews and preview copies are removed from the temp folder when the app closes. Files left by earlier versions are removed at the next start.

## 1.4.0-beta.1 - 2026-11-25

- Join several videos into one. Add clips with the new button beside the timeline zoom or by dropping files onto the timeline, or drop several files on the video at once, and they line up on one timeline in name order. Split the clip under the playhead with X or the scissors button. Drag a clip in the clip lane above the filmstrip to move it, and press its cross or Delete to remove it. Playback runs straight through the clips, and the export joins them into one file. Trim, speed, effects, crop and the audio tracks apply to the joined video. The export takes the size of the largest clip, and smaller or differently shaped clips are fitted inside it with black bars.
- Quick Effects has a Distortion effect. It reprojects the picture from a fisheye (such as a 180° all-sky camera), a normal camera or a 360 video into a normal view, a panorama, a 360 panorama, a fisheye or a little planet. While its row is open, drag the picture to aim and scroll to zoom. When the effect is switched on, it finds the round picture in the frame on show. Fit lens circle shows the source with a ring to adjust it by hand. Rise moves any view up or down without tilting it, so a little planet can sit low in the frame with more sky above it. Fill stretches a fisheye's picture over the part its lens never saw, up to closing a little planet's black centre to a point. Turn, Rise and Fill snap to 0 while dragged. A sky camera's view can turn all the way down. Outside the lens there is nothing to show, so it stays black. The export matches the preview.

## 1.3.0 - 2026-11-10

- Cancel now stops an export even when it is clicked in the first moments after Export, so the existing file is left alone.
- If a finished export cannot replace a locked or read-only file, it is kept beside it, and the message says where.
- Closing the window during an export no longer leaves a part-written file in the export folder.
- Export error messages keep FFmpeg's full explanation when the source has unusual text in its metadata.
- Update and FFmpeg downloads stop with an error and a Retry button when the connection stalls, instead of hanging.
- Checking for updates while one is downloading no longer interrupts the download, and the installer file can no longer be corrupted by two downloads at once.
- Automatic update checks run every hour as intended, not every two hours.
- The default output size setting is kept after a restart.
- Settings are saved safely, so a crash while saving no longer resets them.
- Variable frame rate clips, such as browser screen recordings, export at a normal speed and size with a speed ramp or the Fit quality setting.
- Lossless trims of WMV, OGV and other formats that MP4 cannot hold are offered only as MKV, so they no longer fail after the save dialog.
- Changing track volumes with Normalize on no longer leaves several loudness measurements running at once.
- Install this build on the Alpha channel installs on the first press.
- Quick Effects has a Redact effect. It hides parts of the frame with a blur, a pixelation or a black box. Add up to 8 boxes, drag each one on the picture to place it, and drag its corners to resize it.
- Redactions can be keyframed. Each keyframe sets a box's position, size and whether it shows. The box moves smoothly between keyframes, also in variable frame rate clips such as screen recordings. A lane under the timeline shows each redaction's keyframes: click one to jump to it, drag it to move it, and double-click or right-click it to remove it. The window grows to fit the lane, so the video keeps its size and place.
- Brightness, contrast, saturation, hue shift, blur, vignette and text opacity can each be keyframed on their own. Add a keyframe, move the playhead and change the setting, and the effect changes smoothly between keyframes. Untick "On here" to switch the effect off from a keyframe. Each keyframed effect gets its own row in the keyframe lane.

## 1.3.0-beta.4 - 2026-11-10

- Opening the audio tracks and the keyframe lane at the same moment no longer leaves the video unable to resize with the window.

## 1.3.0-beta.3 - 2026-11-10

- Switching several keyframed effects on or off quickly no longer leaves the video unable to resize with the window.

## 1.3.0-beta.2 - 2026-11-10

- The window grows to fit the keyframe lane under the timeline, so the video keeps its size and place.
- Moving redactions follow their path more closely in variable frame rate clips, such as screen recordings.

## 1.3.0-beta.1 - 2026-11-10

- Cancel now stops an export even when it is clicked in the first moments after Export, so the existing file is left alone.
- If a finished export cannot replace a locked or read-only file, it is kept beside it, and the message says where.
- Closing the window during an export no longer leaves a part-written file in the export folder.
- Export error messages keep FFmpeg's full explanation when the source has unusual text in its metadata.
- Update and FFmpeg downloads stop with an error and a Retry button when the connection stalls, instead of hanging.
- Checking for updates while one is downloading no longer interrupts the download, and the installer file can no longer be corrupted by two downloads at once.
- Automatic update checks run every hour as intended, not every two hours.
- The default output size setting is kept after a restart.
- Settings are saved safely, so a crash while saving no longer resets them.
- Variable frame rate clips, such as browser screen recordings, export at a normal speed and size with a speed ramp or the Fit quality setting.
- Lossless trims of WMV, OGV and other formats that MP4 cannot hold are offered only as MKV, so they no longer fail after the save dialog.
- Changing track volumes with Normalize on no longer leaves several loudness measurements running at once.
- Install this build on the Alpha channel installs on the first press.
- Quick Effects has a Redact effect. It hides parts of the frame with a blur, a pixelation or a black box. Add up to 8 boxes, drag each one on the picture to place it, and drag its corners to resize it.
- Redactions can be keyframed. Each keyframe sets a box's position, size and whether it shows. The box moves smoothly between keyframes. A lane under the timeline shows each redaction's keyframes: click one to jump to it, drag it to move it, and double-click or right-click it to remove it.
- Brightness, contrast, saturation, hue shift, blur, vignette and text opacity can each be keyframed on their own. Add a keyframe, move the playhead and change the setting, and the effect changes smoothly between keyframes. Untick "On here" to switch the effect off from a keyframe. Each keyframed effect gets its own row in the keyframe lane.

## 1.2.0 - 2026-10-02

- Exports can no longer overwrite the video you are editing, even when the chosen file reaches it through a hard link, a folder junction or a differently written path.
- A failed or cancelled export leaves any existing file at the destination untouched. The new export replaces it only after encoding finishes.
- Update checks no longer offer an equivalent build as a newer release.
- Beta installers use numbered versions and keep updating from older releases.

## 1.1.4-beta.2 - 2026-09-12

- Beta installers use numbered versions and preserve updates from older releases.

## 1.1.4-beta.1 - 2026-09-12

- Update checks no longer offer an equivalent build as a newer release.
