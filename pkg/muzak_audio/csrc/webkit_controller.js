(function() {
  'use strict';
  if (window.__muzakPlayer) {
    return;
  }
  var EQ_FREQS = [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
  var mode = 'idle';
  window.__muzakAllowAudio = false;
  window.__muzakPrebuffering = false;
  var currentGen = 0;
  var targetVideoId = '';
  var didEmitEnded = false;
  var hasStartedTarget = false;
  var desiredPlaying = false;
  var active = false;
  var volume = 1.0;
  var muted = false;
  var eq = { enabled: false, preampDb: 0, bands: [0,0,0,0,0,0,0,0,0,0] };
  var prebufferVideoId = '';
  var prebufferSeq = 0;
  var prebufferLoadIssued = false;
  var prebufferIssuedAt = 0;
  var prebufferSameTrackReload = false;
  var isIssuingPrebufferLoad = false;
  var prebufferPollTimer = null;
  var prebufferTimeoutTimer = null;
  var boundVideos = new WeakSet();
  var boundPlayers = new WeakSet();
  var retryTimer = null;
  var telemetryTimer = null;
  var playNudgeCount = 0;
  var lastPlayNudgeMs = 0;
  var audioCtx = null;
  var eqVideoEl = null;
  var mediaSource = null;
  var preampNode = null;
  var filterNodes = [];

  function setMode(nextMode) {
    mode = nextMode;
    window.__muzakAllowAudio = (nextMode === 'active');
    window.__muzakPrebuffering = (nextMode === 'prebuffer');
  }

  function clampVolume(v) {
    if (typeof v !== 'number' || !isFinite(v)) return 1.0;
    return Math.max(0, Math.min(1, v));
  }

  function clampDb(v) {
    if (typeof v !== 'number' || !isFinite(v)) return 0.0;
    return Math.max(-12.0, Math.min(12.0, v));
  }

  function getPlayer() {
    return document.getElementById('movie_player');
  }

  function isPlayerApiReady(player) {
    return !!(player && typeof player.getPlayerState === 'function' && typeof player.getVideoData === 'function' && typeof player.loadVideoById === 'function');
  }

  function getVideo() {
    var player = getPlayer();
    if (player) {
      var pv = player.querySelector('video.html5-main-video') || player.querySelector('video');
      if (pv) return pv;
    }
    return document.querySelector('video.html5-main-video') || document.querySelector('video');
  }

  function isAdPlaying(player) {
    if (!player || !player.classList) return false;
    return player.classList.contains('ad-showing') || player.classList.contains('ad-interrupting');
  }

  function getLoadedVideoId(player) {
    try {
      if (player && typeof player.getVideoData === 'function') {
        var data = player.getVideoData();
        if (data && typeof data.video_id === 'string') {
          return data.video_id;
        }
      }
    } catch (_) {}
    return '';
  }

  function isTransitioning(player) {
    var loadedId = getLoadedVideoId(player);
    return !hasStartedTarget && !!loadedId && !!targetVideoId && loadedId !== targetVideoId;
  }

  function getPlayerState(player) {
    try {
      if (player && typeof player.getPlayerState === 'function') {
        return player.getPlayerState();
      }
    } catch (_) {}
    return -99;
  }

  function getCodecInfo(player, isSuppressed) {
    if (isSuppressed) {
      return { codec: null, bitrateKbps: null };
    }
    var codec = 'WebKit';
    var bitrateKbps = null;
    try {
      if (player && typeof player.getStatsForNerds === 'function') {
        var stats = player.getStatsForNerds();
        if (stats && typeof stats === 'object') {
          var raw = '';
          if (typeof stats.codecs === 'string') raw += ' ' + stats.codecs;
          if (typeof stats.afmt === 'string' || typeof stats.afmt === 'number') raw += ' ' + stats.afmt;
          if (typeof stats.audio_fmt === 'string' || typeof stats.audio_fmt === 'number') raw += ' ' + stats.audio_fmt;
          if (typeof stats.fmt === 'string' || typeof stats.fmt === 'number') raw += ' ' + stats.fmt;
          if (!raw) {
            try { raw = JSON.stringify(stats); } catch (_) {}
          }
          var lower = raw.toLowerCase();
          if (lower.indexOf('opus') !== -1) {
            codec = 'WebKit · Opus';
          } else if (lower.indexOf('mp4a') !== -1 || lower.indexOf('aac') !== -1) {
            codec = 'WebKit · AAC';
          }
          var audioFmt = String(stats.afmt || stats.audio_fmt || stats.fmt || '');
          if (/\b774\b/.test(audioFmt)) bitrateKbps = 256;
          else if (/\b141\b/.test(audioFmt)) bitrateKbps = 256;
          else if (/\b251\b/.test(audioFmt)) bitrateKbps = 160;
          else if (/\b140\b/.test(audioFmt)) bitrateKbps = 128;
          else if (/\b250\b/.test(audioFmt)) bitrateKbps = 70;
          else if (/\b249\b/.test(audioFmt)) bitrateKbps = 50;
          if (codec === 'WebKit' && audioFmt) {
            if (/\b(249|250|251|774)\b/.test(audioFmt)) {
              codec = 'WebKit · Opus';
            } else if (/\b(140|141)\b/.test(audioFmt)) {
              codec = 'WebKit · AAC';
            }
          }
        }
      }
    } catch (_) {}
    return { codec: codec, bitrateKbps: bitrateKbps };
  }

  function computeTimes(player, video, isSuppressed) {
    if (isSuppressed) {
      return { pos: 0, dur: 0 };
    }
    var pos = 0;
    var dur = 0;
    try {
      if (player && typeof player.getCurrentTime === 'function') {
        var pt = player.getCurrentTime();
        if (typeof pt === 'number' && isFinite(pt) && pt >= 0) pos = pt;
      }
    } catch (_) {}
    if (pos === 0 && video && typeof video.currentTime === 'number' && isFinite(video.currentTime) && video.currentTime >= 0) {
      pos = video.currentTime;
    }
    try {
      if (player && typeof player.getDuration === 'function') {
        var pd = player.getDuration();
        if (typeof pd === 'number' && isFinite(pd) && pd > 0) dur = pd;
      }
    } catch (_) {}
    if (dur === 0 && video && typeof video.duration === 'number' && isFinite(video.duration) && video.duration > 0) {
      dur = video.duration;
    }
    return { pos: pos, dur: dur };
  }

  function computeStatus(player, video, isSuppressed) {
    if (didEmitEnded) return 'ended';
    if (isSuppressed) return desiredPlaying ? 'buffering' : 'paused';
    if (!video) return 'buffering';
    if (video.error) return 'error';
    if (video.ended && hasStartedTarget) return 'ended';
    var ps = getPlayerState(player);
    if (ps === 1) return 'playing';
    if (desiredPlaying && !video.paused && !video.ended && video.readyState >= 3) {
      var loadedId = getLoadedVideoId(player);
      if (!loadedId || !targetVideoId || loadedId === targetVideoId) {
        return 'playing';
      }
    }
    if (ps === 2) return 'paused';
    if (ps === 3 || ps === -1 || ps === 5) return desiredPlaying ? 'buffering' : 'paused';
    return desiredPlaying ? 'buffering' : 'paused';
  }

  function postRawMessage(payload) {
    try {
      if (window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.muzakPlayer) {
        window.webkit.messageHandlers.muzakPlayer.postMessage(JSON.stringify(payload));
      }
    } catch (_) {}
  }

  function postEvent(type, statusOverride, errorMsg) {
    if (mode !== 'active') return;
    if (currentGen === 0 && !targetVideoId) return;
    var player = getPlayer();
    var video = getVideo();
    var isSuppressed = isAdPlaying(player) || isTransitioning(player);
    var times = computeTimes(player, video, isSuppressed);
    var info = getCodecInfo(player, isSuppressed);
    var status = statusOverride || computeStatus(player, video, isSuppressed);
    var payload = {
      type: type,
      generation: currentGen,
      videoId: targetVideoId,
      status: status,
      positionSecs: times.pos,
      durationSecs: times.dur,
      codec: info.codec,
      bitrateKbps: info.bitrateKbps,
      error: errorMsg || null
    };
    postRawMessage(payload);
  }

  function stopRetry() {
    if (retryTimer !== null) {
      clearInterval(retryTimer);
      retryTimer = null;
    }
  }

  function stopTelemetry() {
    if (telemetryTimer !== null) {
      clearInterval(telemetryTimer);
      telemetryTimer = null;
    }
  }

  function stopPrebufferTimers() {
    if (prebufferPollTimer !== null) {
      clearInterval(prebufferPollTimer);
      prebufferPollTimer = null;
    }
    if (prebufferTimeoutTimer !== null) {
      clearTimeout(prebufferTimeoutTimer);
      prebufferTimeoutTimer = null;
    }
  }

  function hasBuffered(video, minSecs) {
    try {
      if (video && video.buffered && video.buffered.length > 0) {
        for (var i = 0; i < video.buffered.length; i++) {
          if (video.buffered.start(i) <= 0.1 && video.buffered.end(i) >= minSecs) {
            return true;
          }
        }
      }
    } catch (_) {}
    return false;
  }

  function getPlayerCurrentTime(player) {
    try {
      if (player && typeof player.getCurrentTime === 'function') {
        var pt = player.getCurrentTime();
        if (typeof pt === 'number' && isFinite(pt) && pt >= 0) return pt;
      }
    } catch (_) {}
    return 0;
  }

  function hardMute(player, video) {
    try { if (player && typeof player.mute === 'function') player.mute(); } catch (_) {}
    try { if (player && typeof player.setVolume === 'function') player.setVolume(0); } catch (_) {}
    try {
      if (video) {
        video.muted = true;
        video.volume = 0;
      }
    } catch (_) {}
    try {
      if (preampNode && audioCtx) {
        preampNode.gain.setValueAtTime(0.0, audioCtx.currentTime);
      }
    } catch (_) {}
    try {
      if (audioCtx && audioCtx.state === 'running' && typeof audioCtx.suspend === 'function') {
        audioCtx.suspend().catch(function() {});
      }
    } catch (_) {}
  }

  function stopPlaybackHard(player, video) {
    try { if (player && typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}
    try { if (player && typeof player.stopVideo === 'function') player.stopVideo(); } catch (_) {}
    try { if (video && typeof video.pause === 'function') video.pause(); } catch (_) {}
  }

  function applyVolumeAndMute(player, video) {
    if (mode !== 'active') {
      hardMute(player, video);
      return;
    }
    var vol = clampVolume(volume);
    try {
      if (player && typeof player.setVolume === 'function') {
        player.setVolume(Math.round(vol * 100));
      }
      if (player) {
        if (muted && typeof player.mute === 'function') player.mute();
        else if (!muted && typeof player.unMute === 'function') player.unMute();
      }
    } catch (_) {}
    try {
      if (video) {
        video.volume = vol;
        video.muted = !!muted;
      }
    } catch (_) {}
  }

  function applyEq(video) {
    if (!video) return;
    var enabled = !!(eq && eq.enabled === true);
    if (!enabled) {
      if (mediaSource && eqVideoEl === video && audioCtx) {
        try {
          var nowOff = audioCtx.currentTime;
          if (preampNode) preampNode.gain.setValueAtTime(1.0, nowOff);
          for (var i = 0; i < filterNodes.length; i++) {
            filterNodes[i].gain.setValueAtTime(0.0, nowOff);
          }
          if (audioCtx.state === 'suspended' && desiredPlaying && mode === 'active') {
            audioCtx.resume().catch(function() {});
          }
        } catch (_) {}
      }
      return;
    }
    try {
      if (!audioCtx) {
        var Ctx = window.AudioContext || window.webkitAudioContext;
        if (!Ctx) return;
        audioCtx = new Ctx();
      }
      if (eqVideoEl !== video) {
        try { if (mediaSource) mediaSource.disconnect(); } catch (_) {}
        try { if (preampNode) preampNode.disconnect(); } catch (_) {}
        for (var j = 0; j < filterNodes.length; j++) {
          try { filterNodes[j].disconnect(); } catch (_) {}
        }
        mediaSource = audioCtx.createMediaElementSource(video);
        preampNode = audioCtx.createGain();
        filterNodes = [];
        mediaSource.connect(preampNode);
        var prev = preampNode;
        for (var k = 0; k < EQ_FREQS.length; k++) {
          var filter = audioCtx.createBiquadFilter();
          filter.type = 'peaking';
          filter.frequency.value = EQ_FREQS[k];
          filter.Q.value = 1.41;
          filter.gain.value = 0.0;
          prev.connect(filter);
          prev = filter;
          filterNodes.push(filter);
        }
        prev.connect(audioCtx.destination);
        eqVideoEl = video;
      }
      var now = audioCtx.currentTime;
      var preampDb = clampDb(eq.preampDb);
      preampNode.gain.setValueAtTime(Math.pow(10, preampDb / 20), now);
      var bands = Array.isArray(eq.bands) ? eq.bands : [];
      for (var m = 0; m < filterNodes.length; m++) {
        var db = m < bands.length ? clampDb(bands[m]) : 0.0;
        filterNodes[m].gain.setValueAtTime(db, now);
      }
      if (audioCtx.state === 'suspended' && desiredPlaying && mode === 'active') {
        audioCtx.resume().catch(function() {});
      }
    } catch (_) {}
  }

  function resumeAudioCtxIfNeeded() {
    if (mode !== 'active') return;
    try {
      if (audioCtx && audioCtx.state === 'suspended') {
        audioCtx.resume().catch(function() {});
      }
    } catch (_) {}
  }

  function emitEndedAndStop(player, video) {
    if (didEmitEnded || !active) return;
    didEmitEnded = true;
    desiredPlaying = false;
    active = false;
    window.__muzakAllowAudio = false;
    window.__muzakPrebuffering = false;
    stopRetry();
    stopTelemetry();
    hardMute(player, video);
    stopPlaybackHard(player, video);
    postEvent('ended', 'ended', null);
    setMode('idle');
  }

  function checkEndedOrAutoAdvance(player, video, stateArg) {
    if (!active || didEmitEnded) return false;
    var isAd = isAdPlaying(player);
    var loadedId = getLoadedVideoId(player);
    var ps = (typeof stateArg === 'number' && stateArg !== -99) ? stateArg : getPlayerState(player);
    var matchesTarget = !!(targetVideoId && (!loadedId || loadedId === targetVideoId));
    var videoTime = (video && typeof video.currentTime === 'number' && isFinite(video.currentTime)) ? video.currentTime : 0;
    if (!isAd && matchesTarget && !(video && video.ended) && ps !== 0 && (ps === 1 || (video && !video.paused && videoTime > 0.05))) {
      hasStartedTarget = true;
    }
    if (hasStartedTarget && !didEmitEnded && !isAd && loadedId && targetVideoId && loadedId !== targetVideoId) {
      emitEndedAndStop(player, video);
      return true;
    }
    if (hasStartedTarget && !isAd && matchesTarget && ((video && video.ended) || ps === 0)) {
      emitEndedAndStop(player, video);
      return true;
    }
    return false;
  }

  function finishPrebufferError(reason, player, video) {
    var vid = prebufferVideoId;
    var seq = prebufferSeq;
    stopPrebufferTimers();
    setMode('idle');
    active = false;
    desiredPlaying = false;
    prebufferVideoId = '';
    prebufferLoadIssued = false;
    prebufferIssuedAt = 0;
    prebufferSameTrackReload = false;
    hardMute(player, video);
    stopPlaybackHard(player, video);
    if (vid && seq > 0) {
      postRawMessage({
        type: 'prebufferError',
        videoId: vid,
        seq: seq,
        reason: reason || 'error'
      });
    }
  }

  function checkPrebufferProgress(player, video) {
    if (mode !== 'prebuffer') return;
    hardMute(player, video);
    if (isIssuingPrebufferLoad) return;
    if (!isPlayerApiReady(player) || !video) return;
    bindElements(player, video);
    hardMute(player, video);
    if (!prebufferLoadIssued) {
      prebufferSameTrackReload = (getLoadedVideoId(player) === prebufferVideoId);
      isIssuingPrebufferLoad = true;
      try {
        player.loadVideoById({ videoId: prebufferVideoId, startSeconds: 0 });
        prebufferLoadIssued = true;
        prebufferIssuedAt = Date.now();
      } catch (_) {
        prebufferLoadIssued = false;
        prebufferIssuedAt = 0;
      } finally {
        isIssuingPrebufferLoad = false;
      }
      hardMute(player, video);
      return;
    }
    if (video.error) {
      var errCode = video.error.code ? video.error.code : 0;
      finishPrebufferError('media_error_' + errCode, player, video);
      return;
    }
    var loadedId = getLoadedVideoId(player);
    var ps = getPlayerState(player);
    var curVideoTime = (typeof video.currentTime === 'number' && isFinite(video.currentTime)) ? video.currentTime : 0;
    var elapsedSinceLoad = prebufferIssuedAt > 0 ? (Date.now() - prebufferIssuedAt) : 0;
    var hasValidBuffer = (video.readyState >= 2 && hasBuffered(video, 0.35));
    var isReady = false;
    if (!isAdPlaying(player) && loadedId === prebufferVideoId && !video.error) {
      if (prebufferSameTrackReload) {
        isReady = (elapsedSinceLoad >= 120 && hasValidBuffer && curVideoTime < 2.0);
      } else {
        isReady = (hasValidBuffer || (video.readyState >= 2 && curVideoTime < 2.0 && (ps === 1 || curVideoTime > 0.01)));
      }
    }
    if (isReady) {
      var readyVid = prebufferVideoId;
      var readySeq = prebufferSeq;
      setMode('prebuffered');
      stopPrebufferTimers();
      hardMute(player, video);
      try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}
      try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}
      if (curVideoTime > 0.02 || getPlayerCurrentTime(player) > 0.02) {
        try { if (typeof player.seekTo === 'function') player.seekTo(0, true); } catch (_) {}
        hardMute(player, video);
        try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}
        try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}
      }
      postRawMessage({
        type: 'prebufferReady',
        videoId: readyVid,
        seq: readySeq
      });
    }
  }

  function bindElements(player, video) {
    if (video && !boundVideos.has(video)) {
      boundVideos.add(video);
      applyVolumeAndMute(player, video);
      if (mode === 'active') {
        applyEq(video);
      }
      var events = [
        'play', 'playing', 'pause', 'waiting', 'stalled', 'seeking', 'seeked',
        'ended', 'error', 'loadedmetadata', 'durationchange',
        'loadeddata', 'canplay', 'progress', 'timeupdate', 'volumechange'
      ];
      for (var i = 0; i < events.length; i++) {
        (function(evName) {
          video.addEventListener(evName, function() {
            var p = getPlayer();
            if (mode === 'prebuffer') {
              hardMute(p, video);
              if (evName === 'error') {
                if (!prebufferLoadIssued) return;
                var pbCode = (video.error && video.error.code) ? video.error.code : 0;
                finishPrebufferError('media_error_' + pbCode, p, video);
                return;
              }
              if (evName === 'loadeddata' || evName === 'canplay' || evName === 'progress' ||
                  evName === 'timeupdate' || evName === 'play' || evName === 'playing' ||
                  evName === 'volumechange') {
                checkPrebufferProgress(p, video);
              }
              return;
            }
            if (mode === 'prebuffered') {
              hardMute(p, video);
              if (evName === 'error') {
                var pbdCode = (video.error && video.error.code) ? video.error.code : 0;
                finishPrebufferError('media_error_' + pbdCode, p, video);
                return;
              }
              if (evName === 'play' || evName === 'playing' || evName === 'volumechange' ||
                  (evName === 'timeupdate' && (!video.paused || video.currentTime > 0.05))) {
                try { if (p && typeof p.pauseVideo === 'function') p.pauseVideo(); } catch (_) {}
                try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}
              }
              return;
            }
            if (mode !== 'active') {
              hardMute(p, video);
              if (evName === 'play' || evName === 'playing') {
                stopPlaybackHard(p, video);
              }
              return;
            }
            if (evName === 'loadeddata' || evName === 'canplay' || evName === 'progress' ||
                evName === 'timeupdate' || evName === 'volumechange') {
              return;
            }
            if (!active || didEmitEnded) return;
            if (evName === 'error') {
              var code = (video.error && video.error.code) ? video.error.code : 0;
              postEvent('error', 'error', 'HTMLMediaElement error code ' + code);
              return;
            }
            if (evName === 'play' || evName === 'playing') {
              resumeAudioCtxIfNeeded();
            }
            if (checkEndedOrAutoAdvance(p, video, -99)) return;
            postEvent('state', null, null);
          });
        })(events[i]);
      }
    }
    if (isPlayerApiReady(player) && !boundPlayers.has(player) && typeof player.addEventListener === 'function') {
      boundPlayers.add(player);
      try {
        player.addEventListener('onStateChange', function(state) {
          var v = getVideo();
          if (mode === 'prebuffer') {
            hardMute(player, v);
            checkPrebufferProgress(player, v);
            return;
          }
          if (mode === 'prebuffered') {
            hardMute(player, v);
            if (state === 1) {
              try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}
              try { if (v && typeof v.pause === 'function') v.pause(); } catch (_) {}
            }
            return;
          }
          if (mode !== 'active') {
            hardMute(player, v);
            if (state === 1) {
              stopPlaybackHard(player, v);
            }
            return;
          }
          if (!active || didEmitEnded) return;
          if (state === 1) {
            resumeAudioCtxIfNeeded();
          }
          if (checkEndedOrAutoAdvance(player, v, state)) return;
          postEvent('state', null, null);
        });
        player.addEventListener('onError', function(errCode) {
          var v = getVideo();
          if (mode === 'prebuffer') {
            if (!prebufferLoadIssued) return;
            finishPrebufferError('player_error_' + String(errCode), player, v);
            return;
          }
          if (mode === 'prebuffered') {
            finishPrebufferError('player_error_' + String(errCode), player, v);
            return;
          }
          if (mode !== 'active') {
            hardMute(player, v);
            return;
          }
          if (!active || didEmitEnded) return;
          postEvent('error', 'error', 'YouTube player error code ' + String(errCode));
        });
      } catch (_) {}
    }
  }

  function startTelemetry() {
    stopTelemetry();
    telemetryTimer = setInterval(function() {
      if (mode !== 'active' || !active || didEmitEnded) {
        stopTelemetry();
        return;
      }
      var player = getPlayer();
      var video = getVideo();
      bindElements(player, video);
      if (checkEndedOrAutoAdvance(player, video, -99)) return;
      if (video && desiredPlaying && !hasStartedTarget && video.paused && !video.ended && !isAdPlaying(player) && !isTransitioning(player)) {
        var ps = getPlayerState(player);
        var nowMs = Date.now();
        if (ps !== 1 && ps !== 3 && playNudgeCount < 6 && (nowMs - lastPlayNudgeMs) >= 600) {
          playNudgeCount += 1;
          lastPlayNudgeMs = nowMs;
          try { if (player && typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}
          try { var pr = video.play(); if (pr && typeof pr.catch === 'function') pr.catch(function() {}); } catch (_) {}
        }
      }
      postEvent('state', null, null);
    }, 150);
  }

  function enterStandbyIdle(player, video) {
    stopRetry();
    stopTelemetry();
    stopPrebufferTimers();
    setMode('idle');
    active = false;
    desiredPlaying = false;
    didEmitEnded = false;
    hasStartedTarget = false;
    targetVideoId = '';
    currentGen = 0;
    prebufferVideoId = '';
    prebufferLoadIssued = false;
    prebufferIssuedAt = 0;
    prebufferSameTrackReload = false;
    if (player || video) {
      bindElements(player, video);
    }
    hardMute(player, video);
    stopPlaybackHard(player, video);
  }

  function startPrebuffer(cmd) {
    stopRetry();
    stopTelemetry();
    stopPrebufferTimers();
    var vid = typeof cmd.videoId === 'string' ? cmd.videoId : '';
    var seq = typeof cmd.seq === 'number' ? cmd.seq : 0;
    setMode('prebuffer');
    active = false;
    desiredPlaying = false;
    didEmitEnded = false;
    hasStartedTarget = false;
    targetVideoId = '';
    currentGen = 0;
    prebufferVideoId = vid;
    prebufferSeq = seq;
    prebufferLoadIssued = false;
    prebufferIssuedAt = 0;
    prebufferSameTrackReload = false;

    var player = getPlayer();
    var video = getVideo();
    hardMute(player, video);

    if (!vid) {
      finishPrebufferError('empty_video_id', player, video);
      return;
    }

    prebufferTimeoutTimer = setTimeout(function() {
      if (mode !== 'prebuffer' || prebufferSeq !== seq) return;
      finishPrebufferError('timeout', getPlayer(), getVideo());
    }, 6000);

    checkPrebufferProgress(player, video);
    if (mode === 'prebuffer' && prebufferSeq === seq) {
      prebufferPollTimer = setInterval(function() {
        if (mode !== 'prebuffer' || prebufferSeq !== seq) {
          stopPrebufferTimers();
          return;
        }
        checkPrebufferProgress(getPlayer(), getVideo());
      }, 60);
    }
  }

  function loadTrack(cmd) {
    stopRetry();
    stopTelemetry();
    stopPrebufferTimers();
    setMode('active');
    prebufferVideoId = '';
    prebufferLoadIssued = false;
    prebufferIssuedAt = 0;
    prebufferSameTrackReload = false;
    currentGen = typeof cmd.generation === 'number' ? cmd.generation : 0;
    targetVideoId = typeof cmd.videoId === 'string' ? cmd.videoId : '';
    didEmitEnded = false;
    hasStartedTarget = false;
    desiredPlaying = cmd.desiredPlaying !== false;
    active = true;
    playNudgeCount = 0;
    lastPlayNudgeMs = 0;
    if (typeof cmd.volume === 'number') volume = clampVolume(cmd.volume);
    if (typeof cmd.muted === 'boolean') muted = cmd.muted;
    if (cmd.eq && typeof cmd.eq === 'object') eq = cmd.eq;
    var alreadyNavigated = !!cmd.alreadyNavigated;
    var startedAt = Date.now();
    var issuedLoad = false;

    function attemptAttachAndStart() {
      if (mode !== 'active' || !active || didEmitEnded) {
        stopRetry();
        return true;
      }
      var player = getPlayer();
      var video = getVideo();
      if (!isPlayerApiReady(player) || !video) {
        if (Date.now() - startedAt > 15000) {
          stopRetry();
          active = false;
          postEvent('error', 'error', 'Timed out waiting for YouTube Music player');
          setMode('idle');
          return true;
        }
        return false;
      }
      bindElements(player, video);
      applyVolumeAndMute(player, video);
      applyEq(video);
      if (!issuedLoad) {
        issuedLoad = true;
        var loadedId = getLoadedVideoId(player);
        var needsLoad = !alreadyNavigated || (loadedId && loadedId !== targetVideoId);
        if (needsLoad) {
          if (!desiredPlaying && typeof player.cueVideoById === 'function') {
            try { player.cueVideoById({ videoId: targetVideoId, startSeconds: 0 }); } catch (_) {}
          } else if (typeof player.loadVideoById === 'function') {
            try { player.loadVideoById({ videoId: targetVideoId, startSeconds: 0 }); } catch (_) {}
          }
        }
      }
      if (desiredPlaying) {
        resumeAudioCtxIfNeeded();
        try { if (typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}
        try { var pr = video.play(); if (pr && typeof pr.catch === 'function') pr.catch(function() {}); } catch (_) {}
      } else {
        try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}
        try { video.pause(); } catch (_) {}
      }
      stopRetry();
      if (desiredPlaying) {
        startTelemetry();
      } else {
        stopTelemetry();
      }
      postEvent('state', desiredPlaying ? 'buffering' : 'paused', null);
      return true;
    }

    if (!attemptAttachAndStart()) {
      retryTimer = setInterval(attemptAttachAndStart, 100);
    }
  }

  function activateTrack(cmd) {
    var vid = typeof cmd.videoId === 'string' ? cmd.videoId : '';
    var wasPrebuffered = (mode === 'prebuffered' && prebufferVideoId === vid);
    var wasPrebuffering = (mode === 'prebuffer' && prebufferVideoId === vid && prebufferLoadIssued);
    stopRetry();
    stopTelemetry();
    stopPrebufferTimers();
    prebufferVideoId = '';
    prebufferLoadIssued = false;
    prebufferIssuedAt = 0;
    prebufferSameTrackReload = false;
    setMode('active');
    currentGen = typeof cmd.generation === 'number' ? cmd.generation : 0;
    targetVideoId = vid;
    didEmitEnded = false;
    hasStartedTarget = false;
    desiredPlaying = cmd.desiredPlaying !== false;
    active = true;
    playNudgeCount = 0;
    lastPlayNudgeMs = 0;
    if (typeof cmd.volume === 'number') volume = clampVolume(cmd.volume);
    if (typeof cmd.muted === 'boolean') muted = cmd.muted;
    if (cmd.eq && typeof cmd.eq === 'object') eq = cmd.eq;

    var player = getPlayer();
    var video = getVideo();
    if (wasPrebuffered && isPlayerApiReady(player) && video && !video.error && getLoadedVideoId(player) === vid) {
      bindElements(player, video);
      if (computeTimes(player, video, false).pos > 0.05) {
        try { if (typeof player.seekTo === 'function') player.seekTo(0, true); } catch (_) {}
      }
      applyVolumeAndMute(player, video);
      applyEq(video);
      if (desiredPlaying) {
        resumeAudioCtxIfNeeded();
        try { var pr1 = video.play(); if (pr1 && typeof pr1.catch === 'function') pr1.catch(function() {}); } catch (_) {}
        try { if (typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}
        startTelemetry();
      } else {
        try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}
        try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}
        stopTelemetry();
      }
      postEvent('state', null, null);
      return;
    }
    if (wasPrebuffering && isPlayerApiReady(player) && video && !video.error) {
      bindElements(player, video);
      if (getLoadedVideoId(player) === targetVideoId && computeTimes(player, video, false).pos > 0.05) {
        try { if (typeof player.seekTo === 'function') player.seekTo(0, true); } catch (_) {}
      }
      applyVolumeAndMute(player, video);
      applyEq(video);
      if (desiredPlaying) {
        resumeAudioCtxIfNeeded();
        try { if (typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}
        try { var pr2 = video.play(); if (pr2 && typeof pr2.catch === 'function') pr2.catch(function() {}); } catch (_) {}
        startTelemetry();
      } else {
        try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}
        try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}
        stopTelemetry();
      }
      postEvent('state', desiredPlaying ? 'buffering' : 'paused', null);
      return;
    }
    loadTrack({
      generation: currentGen,
      videoId: targetVideoId,
      volume: volume,
      muted: muted,
      eq: eq,
      desiredPlaying: desiredPlaying,
      alreadyNavigated: false
    });
  }

  function dispatch(cmd) {
    if (!cmd || typeof cmd !== 'object') return;
    var action = cmd.action;
    if (action === 'loadTrack') {
      loadTrack(cmd);
      return;
    }
    if (action === 'prebuffer') {
      startPrebuffer(cmd);
      return;
    }
    if (action === 'activate') {
      activateTrack(cmd);
      return;
    }
    var player = getPlayer();
    var video = getVideo();
    if (action === 'standbyIdle') {
      enterStandbyIdle(player, video);
      return;
    }
    if (action === 'play') {
      if ((didEmitEnded || !active) && (currentGen !== 0 || targetVideoId)) {
        setMode('active');
        didEmitEnded = false;
        active = true;
        hasStartedTarget = false;
        playNudgeCount = 0;
        lastPlayNudgeMs = 0;
        desiredPlaying = true;
        applyVolumeAndMute(player, video);
        applyEq(video);
      }
      if (mode !== 'active') {
        return;
      }
      desiredPlaying = true;
      resumeAudioCtxIfNeeded();
      if (active && !didEmitEnded) {
        startTelemetry();
      }
      try { if (player && typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}
      try { if (video) { var p = video.play(); if (p && typeof p.catch === 'function') p.catch(function() {}); } } catch (_) {}
    } else if (action === 'pause') {
      desiredPlaying = false;
      stopTelemetry();
      try { if (player && typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}
      try { if (video && typeof video.pause === 'function') video.pause(); } catch (_) {}
      if (mode === 'active' && active && !didEmitEnded) {
        postEvent('state', 'paused', null);
      }
    } else if (action === 'stop') {
      stopRetry();
      stopTelemetry();
      stopPrebufferTimers();
      setMode('idle');
      desiredPlaying = false;
      active = false;
      didEmitEnded = false;
      hasStartedTarget = false;
      currentGen = 0;
      targetVideoId = '';
      prebufferVideoId = '';
      prebufferLoadIssued = false;
      prebufferIssuedAt = 0;
      prebufferSameTrackReload = false;
      hardMute(player, video);
      stopPlaybackHard(player, video);
    } else if (action === 'seek') {
      var secs = (typeof cmd.seconds === 'number' && isFinite(cmd.seconds) && cmd.seconds >= 0) ? cmd.seconds : 0;
      if ((didEmitEnded || !active) && (currentGen !== 0 || targetVideoId)) {
        setMode('active');
        didEmitEnded = false;
        active = true;
        applyVolumeAndMute(player, video);
        applyEq(video);
        if (desiredPlaying) {
          startTelemetry();
        }
      }
      if (mode !== 'active') {
        return;
      }
      try {
        if (player && typeof player.seekTo === 'function') {
          player.seekTo(secs, true);
        } else if (video) {
          video.currentTime = secs;
        }
      } catch (_) {}
      if (active && !didEmitEnded) {
        postEvent('state', null, null);
      }
    } else if (action === 'setVolume') {
      if (typeof cmd.volume === 'number') {
        volume = clampVolume(cmd.volume);
        applyVolumeAndMute(player, video);
      }
    } else if (action === 'setMuted') {
      muted = !!cmd.muted;
      applyVolumeAndMute(player, video);
    } else if (action === 'setEq') {
      if (cmd.eq && typeof cmd.eq === 'object') {
        eq = cmd.eq;
        if (mode === 'active') applyEq(video);
      }
    } else if (action === 'teardown') {
      stopRetry();
      stopTelemetry();
      stopPrebufferTimers();
      setMode('idle');
      desiredPlaying = false;
      active = false;
      didEmitEnded = false;
      hasStartedTarget = false;
      currentGen = 0;
      targetVideoId = '';
      prebufferVideoId = '';
      prebufferLoadIssued = false;
      prebufferIssuedAt = 0;
      prebufferSameTrackReload = false;
      hardMute(player, video);
      stopPlaybackHard(player, video);
      try { if (audioCtx && typeof audioCtx.close === 'function') audioCtx.close(); } catch (_) {}
      audioCtx = null;
      eqVideoEl = null;
      mediaSource = null;
      preampNode = null;
      filterNodes = [];
    }
  }

  window.__muzakPlayer = { dispatch: dispatch };
})();
