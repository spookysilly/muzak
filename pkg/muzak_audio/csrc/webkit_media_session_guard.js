(function() {
  'use strict';
  try {
    var noop = function() {};
    var stub = {
      setActionHandler: noop,
      setPositionState: noop,
      setCameraActive: noop,
      setMicrophoneActive: noop
    };
    Object.defineProperty(stub, 'metadata', {
      configurable: true,
      get: function() { return null; },
      set: noop
    });
    Object.defineProperty(stub, 'playbackState', {
      configurable: true,
      get: function() { return 'none'; },
      set: noop
    });
    var replaced = false;
    try {
      Object.defineProperty(navigator, 'mediaSession', {
        configurable: true,
        get: function() { return stub; }
      });
      replaced = true;
    } catch (_) {}
    if (!replaced && navigator && navigator.mediaSession) {
      var ms = navigator.mediaSession;
      try { ms.setActionHandler = noop; } catch (_) {}
      try { ms.setPositionState = noop; } catch (_) {}
      try {
        Object.defineProperty(ms, 'metadata', {
          configurable: true,
          get: function() { return null; },
          set: noop
        });
      } catch (_) {}
      try {
        Object.defineProperty(ms, 'playbackState', {
          configurable: true,
          get: function() { return 'none'; },
          set: noop
        });
      } catch (_) {}
    }
  } catch (_) {}
  try {
    window.__muzakAllowAudio = false;
    window.__muzakPrebuffering = false;
    if (!window.__muzakAudioGuardInstalled && typeof HTMLMediaElement !== 'undefined' && HTMLMediaElement.prototype) {
      window.__muzakAudioGuardInstalled = true;
      var mutedDesc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'muted');
      if (mutedDesc && typeof mutedDesc.set === 'function' && mutedDesc.configurable !== false) {
        var origMutedGet = mutedDesc.get;
        var origMutedSet = mutedDesc.set;
        try {
          Object.defineProperty(HTMLMediaElement.prototype, 'muted', {
            configurable: true,
            enumerable: !!mutedDesc.enumerable,
            get: function() {
              return origMutedGet ? origMutedGet.call(this) : true;
            },
            set: function(val) {
              origMutedSet.call(this, window.__muzakAllowAudio ? !!val : true);
            }
          });
        } catch (_) {}
      }
      var volumeDesc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'volume');
      if (volumeDesc && typeof volumeDesc.set === 'function' && volumeDesc.configurable !== false) {
        var origVolumeGet = volumeDesc.get;
        var origVolumeSet = volumeDesc.set;
        try {
          Object.defineProperty(HTMLMediaElement.prototype, 'volume', {
            configurable: true,
            enumerable: !!volumeDesc.enumerable,
            get: function() {
              return origVolumeGet ? origVolumeGet.call(this) : 0;
            },
            set: function(val) {
              origVolumeSet.call(this, window.__muzakAllowAudio ? val : 0);
            }
          });
        } catch (_) {}
      }
    }
    if (!window.__muzakAudioCaptureInstalled && typeof document !== 'undefined' && document && typeof document.addEventListener === 'function') {
      window.__muzakAudioCaptureInstalled = true;
      var enforceSilence = function(ev) {
        if (window.__muzakAllowAudio) return;
        var el = ev && ev.target;
        if (!el || (el.tagName !== 'VIDEO' && el.tagName !== 'AUDIO')) return;
        try { if (!el.muted) el.muted = true; } catch (_) {}
        try { if (el.volume !== 0) el.volume = 0; } catch (_) {}
        if (!window.__muzakPrebuffering) {
          var evType = ev && ev.type;
          if (evType === 'play' || evType === 'playing' || !el.paused) {
            try { if (typeof el.pause === 'function') el.pause(); } catch (_) {}
          }
        }
      };
      var guardEvents = ['play', 'playing', 'volumechange', 'loadedmetadata'];
      for (var gi = 0; gi < guardEvents.length; gi++) {
        document.addEventListener(guardEvents[gi], enforceSilence, true);
      }
    }
  } catch (_) {}
})();
