(function(){
  "use strict";
  var reduce = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  function load(k){ try{ return localStorage.getItem(k); }catch(e){ return null; } }
  function save(k,v){ try{ localStorage.setItem(k,v); }catch(e){} }

  /* ================= scroll-reveal (Framer-style) ================= */
  var reveals = [].slice.call(document.querySelectorAll(".reveal,.reveal-scale"));
  if ("IntersectionObserver" in window && !reduce){
    var io = new IntersectionObserver(function(entries){
      entries.forEach(function(en){
        if (en.isIntersecting){ en.target.classList.add("in"); io.unobserve(en.target); }
      });
    }, {threshold:.12, rootMargin:"0px 0px -8% 0px"});
    reveals.forEach(function(el){ io.observe(el); });
  } else {
    reveals.forEach(function(el){ el.classList.add("in"); });
  }

  /* ================= region-based pricing (IP location) =================
     Priority: 1. manual override saved on this device
               2. cached IP lookup (< 24h old)
               3. live IP lookup via ipwho.is  (free, no key, CORS-enabled)
               4. time-zone fallback
     India -> INR plans; everywhere else -> international USD plans.      */
  var btnIn = document.getElementById("btn-in"),
      btnIntl = document.getElementById("btn-intl"),
      gridIn = document.getElementById("pricing-in"),
      gridIntl = document.getElementById("pricing-intl"),
      note = document.getElementById("detect-note");

  function setMode(mode, source){
    var india = mode === "in";
    btnIn.setAttribute("aria-pressed", india ? "true" : "false");
    btnIntl.setAttribute("aria-pressed", india ? "false" : "true");
    gridIn.classList.toggle("hidden", !india);
    gridIntl.classList.toggle("hidden", india);
    if (note){
      if (source === "manual")   note.textContent = "Prices switched manually — saved for your next visit.";
      else if (source === "manual-first") note.textContent = "Showing " + (india ? "India (₹)" : "international ($)") + " pricing — your saved choice.";
      else if (source && source.indexOf("location") === 0)
        note.textContent = "Showing " + (india ? "India (₹)" : "international ($)") + " pricing — set from your location" + source.slice(8) + ".";
      else if (source && source.indexOf("timezone") === 0)
        note.textContent = "Showing " + (india ? "India (₹)" : "international ($)") + " pricing — set from your time zone" + source.slice(8) + ".";
    }
  }

  function modeFromCC(cc){ return cc === "IN" ? "in" : "intl"; }

  function lookupIP(cb){
    var done = false, ctl = ("AbortController" in window) ? new AbortController() : null;
    var timer = ctl ? setTimeout(function(){ if(!done){ done = true; ctl.abort(); } }, 3500) : null;
    var opts = ctl ? {signal: ctl.signal} : {};
    fetch("https://ipwho.is/", opts)
      .then(function(r){ return r.json(); })
      .then(function(d){
        if (done) return; done = true; if (timer) clearTimeout(timer);
        var cc = (d && d.success !== false && d.country_code) || "";
        save("mr_geo", JSON.stringify({cc: cc, country: (d && d.country) || cc, t: Date.now()}));
        cb(modeFromCC(cc), "location (" + ((d && d.country) || "unknown") + ")");
      })
      .catch(function(){
        if (done) return; done = true; if (timer) clearTimeout(timer);
        var tz = ""; try { tz = Intl.DateTimeFormat().resolvedOptions().timeZone || ""; } catch(e){}
        cb(/Kolkata|Calcutta/i.test(tz) ? "in" : "intl", "timezone (" + tz + ")");
      });
  }

  function resolveRegion(){
    var saved = load("mr_region");
    if (saved === "in" || saved === "intl"){ setMode(saved, "manual-first"); return; }
    try {
      var g = JSON.parse(load("mr_geo") || "null");
      if (g && Date.now() - g.t < 864e5){
        setMode(modeFromCC(g.cc), "location (" + (g.country || "unknown") + ")");
        lookupIP(function(){}); /* refresh cache quietly */
        return;
      }
    } catch(e){}
    /* instant guess from time zone so there is no flash, then refine by IP */
    var tz = ""; try { tz = Intl.DateTimeFormat().resolvedOptions().timeZone || ""; } catch(e){}
    setMode(/Kolkata|Calcutta/i.test(tz) ? "in" : "intl", "timezone (" + tz + ")");
    lookupIP(function(mode, source){
      if (load("mr_region")) return; /* user chose manually meanwhile */
      setMode(mode, source);
    });
  }

  btnIn.addEventListener("click", function(){ save("mr_region","in"); setMode("in", "manual"); });
  btnIntl.addEventListener("click", function(){ save("mr_region","intl"); setMode("intl", "manual"); });
  resolveRegion();

  /* ================= mobile menu ================= */
  var mm = document.getElementById("mobile-menu"), hb = document.getElementById("hamburger");
  hb.addEventListener("click", function(){
    var open = mm.classList.toggle("open");
    hb.setAttribute("aria-expanded", open ? "true" : "false");
  });
  mm.addEventListener("click", function(e){
    if (e.target.closest("a")){ mm.classList.remove("open"); hb.setAttribute("aria-expanded","false"); }
  });

  /* ================= download: OS detection =================
     Highlights the installer card for the visitor's platform and
     points the hero button straight at the right file.
     Installers live in the GitHub releases of
     Valluruvijay/interview-assistant-rust.                        */
  var heroDl = document.getElementById("hero-dl"),
      heroTxt = document.getElementById("hero-dl-txt"),
      dlCards = [].slice.call(document.querySelectorAll(".dl-card[data-os]"));
  (function detectOS(){
    var ua = navigator.userAgent || "";
    var pf = (navigator.platform || "") + " " + ua;
    var os = "win-x64"; /* sensible default */
    if (/Macintosh|Mac OS X|MacIntel|MacPPC|Mac68K/i.test(pf) && !/iPhone|iPad|iPod/i.test(ua)) os = "mac";
    else if (/Windows|Win32|Win64/i.test(pf)) os = /ARM/i.test(ua) ? "win-arm" : "win-x64";
    else if (/Linux|X11|CrOS/i.test(pf) && !/Android/i.test(ua)) os = "other";

    var label = { "win-x64":"Download for Windows", "win-arm":"Download for Windows", "mac":"Download for macOS", "other":"Get the app" };
    if (heroDl){
      if (os === "mac") heroDl.href = heroDl.getAttribute("data-mac") || heroDl.href;
      else if (os === "win-arm") heroDl.href = heroDl.getAttribute("data-arm") || heroDl.href;
      else if (os === "other") heroDl.href = "#download";
      if (heroTxt) heroTxt.textContent = label[os] || "Get the app";
    }
    if (os !== "other"){
      dlCards.forEach(function(c){ if (c.getAttribute("data-os") === os) c.classList.add("rec"); });
    }
  })();

  /* ================= year ================= */
  document.getElementById("yr").textContent = new Date().getFullYear();

  /* ================= hero app-window mock ================= */
  (function(){
    var email = document.getElementById("aw-email"),
        pass  = document.getElementById("aw-pass"),
        go    = document.getElementById("aw-go"),
        eye   = document.getElementById("aw-eye"),
        pwMasked = false;

    if (!email || !pass || !go) return;

    /* eye icon: simulate showing / hiding a typed password */
    if (eye && pass.firstChild){
      eye.addEventListener("click", function(){
        pwMasked = !pwMasked;
        pass.firstChild.nodeValue = pwMasked ? "•••••••••••" : "Enter your password";
        pass.classList.toggle("masked", pwMasked);
      });
    }

    /* soft focus walkthrough: email → password → sign-in */
    if (!reduce){
      var seq = [email, pass, go], si = 0;
      setInterval(function(){
        seq.forEach(function(el){ el.classList.remove("focus"); });
        seq[si % seq.length].classList.add("focus");
        si++;
      }, 2600);
    }
  })();
})();

