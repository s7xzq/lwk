lowkey - background music for gaming
====================================

A small, clean music player window. It streams the audio (never the video)
from YouTube and SoundCloud, can save songs as MP3s for offline listening,
and stays out of your game's way:

  - lowkey's window: about 4 MB of memory, ~0% CPU
  - playback is done by mpv: roughly 20-40 MB of memory, well under 1% CPU
  - no GPU use at all: the window is drawn on the CPU, and only the parts
    that change get redrawn; nothing is drawn while it's minimized
  - runs at below-normal CPU priority, so your game always comes first
  - each song downloads in one quick burst, then the network goes quiet
  - the next song is prepared in the background, so songs change over with
    no gap
  - saved songs play straight from disk, with zero network use

Open Settings (the sliders icon, top right) to see lowkey's live memory
and CPU use, counted the same way Task Manager counts them.

Browsing costs nothing until you click: searching, opening a playlist or a
profile, or loading more each does a short lookup in the background. The
window never waits on it, so there's no input lag.


FIRST-TIME SETUP (about 2 minutes)
----------------------------------
1. Unzip into a folder you'll keep, for example Documents\lowkey.
   (Updating from an older lowkey? Just replace lowkey.exe; your settings
   are kept.)

2. Double-click lowkey.exe.
   If Windows shows "Windows protected your PC", click "More info" ->
   "Run anyway". (It's unsigned simply because it's your own program.)

3. If anything is missing, lowkey shows a setup screen. Click
   "Install them for me" and it installs these free tools with winget:
       mpv     - plays the audio
       yt-dlp  - searches and streams YouTube/SoundCloud
       Deno    - yt-dlp needs it to unlock YouTube streams
       ffmpeg  - turns downloads into MP3s
   mpv's installer may ask for permission (click Yes).

   No winget? Install "App Installer" from the Microsoft Store. Or put
   mpv.exe, yt-dlp.exe, deno.exe, ffmpeg.exe and ffprobe.exe into a folder
   called "bin" next to lowkey.exe.


USING IT
--------
Search    Type, press Enter. Pick YouTube or SoundCloud next to the box,
          and what to look for underneath:
            YouTube:     Songs, Playlists
            SoundCloud:  Tracks, Playlists, People
          You can also paste a link to a song, a playlist, or a SoundCloud
          profile; playlists and profiles open straight away.
          On a song:
            Listen    - stream it now
            Download  - save it as an MP3 (it then shows "Saved")
            +         - add it to the queue
          On a playlist: Open (see its songs), Play all, or + to queue it.
          On a SoundCloud song, click the artist's name to see their profile.

Playlists Play all, Shuffle, Queue all, or Download all (saves every song,
          one at a time in the background). Each song also has its own
          Listen / Download / + buttons.

Listen vs +
          Listen plays the list you're in (a playlist, someone's likes,
          tracks or reposts, your library) starting from that song, and
          keeps going through it. It never adds anything to your queue.
          + adds a song to your queue. Queued songs play next, then the
          list carries on where it left off.
          (Listen on a search result plays just that one song.)

Profiles  A SoundCloud profile has Tracks, Playlists, Reposts and Likes.
          Long lists load 100 at a time; click "Load more" for the rest.
          When you're playing through a long list, the next 100 load by
          themselves as you get near the end.
          Use the back arrow to return to where you were.

Queue     Now playing, then your queue (songs you added with +), then
          what's coming up from the list you're playing. Click a song to
          jump to it, X to skip it. "Clear queue" only removes the songs you
          added yourself; Shuffle mixes up what's coming next.

Library   Your saved songs. Play all, Shuffle, or filter by name.

Bottom    Play/pause, previous/next, click or drag the bar to seek, the
bar       download button saves the current song, shuffle, repeat
          (off / all / one), and volume.


WHILE GAMING (these work even when the game has focus)
-------------------------------------------------------
  Ctrl+Alt+P        play / pause     (your keyboard's media keys work too)
  Ctrl+Alt+N / B    next / previous
  Ctrl+Alt+= / -    volume up / down
  Ctrl+Alt+D        save the current song as an MP3

Minimize lowkey while you play: it uses even less when minimized.
Closing the window stops the music.


SETTINGS
--------
Settings page -> "Edit settings file" opens lowkey.conf in Notepad. You can
change where MP3s are saved (default: Music\lowkey), the default search
site, hotkeys, CPU priority, buffering, MP3 quality and a download speed
cap. Click "Reload settings" to apply most changes right away (restart for
hotkey or mpv buffer changes).


TROUBLESHOOTING
---------------
YouTube songs won't play, or searches fail:
    Settings -> "Update yt-dlp". YouTube changes things often, and yt-dlp
    usually has a fix out within days.

SoundCloud playlist/people search or a profile won't load:
    Settings -> "Update yt-dlp", then try again. (These lookups use curl,
    which comes with Windows 10 and 11, plus the access key yt-dlp keeps.)

"Sign in to confirm you're not a bot":
    In lowkey.conf, set   ytdlp_extra_args = --cookies-from-browser firefox
    (or chrome / edge, whichever browser you're logged into YouTube with).

A hotkey does nothing:
    Another app already uses it (lowkey says so when it starts). Pick a
    different one in lowkey.conf.

Audio crackles during a very CPU-heavy game:
    Set   priority = normal   in lowkey.conf.

A small ping spike right when a new song starts:
    Set   buffer_secs = 30   in lowkey.conf.

Sound comes out of the wrong device:
    lowkey uses your Windows default device. To pick another, run
    "mpv --audio-device=help" in a terminal, then add
    --audio-device=<name> to mpv_extra_args in lowkey.conf.

lowkey closed unexpectedly:
    Look for lowkey-crash.txt next to lowkey.exe and send me what it says.


UNINSTALL
---------
Delete the folder. To remove the tools too, run these in PowerShell:
    winget uninstall -e --id shinchiro.mpv
    winget uninstall -e --id yt-dlp.yt-dlp
    winget uninstall -e --id DenoLand.Deno
    winget uninstall -e --id Gyan.FFmpeg

Note: saving YouTube audio is against YouTube's terms of service, and
copyright still applies to songs you download. Creative Commons tracks and
SoundCloud tracks whose artists allow downloads are fine.
