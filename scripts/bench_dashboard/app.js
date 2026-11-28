"use strict";

const metrics = [
  ["power_W", "Power", "W"], ["voltage_V", "Voltage", "V"],
  ["current_A", "Current", "A"], ["temperature_C", "Temperature", "°C"]
];
const colors = ["#69dcba", "#f6be75", "#90baff", "#e996ba", "#b4d377", "#ad9eff", "#59d2ef", "#f89672"];
const charts = new Map(), streams = new Map(), sourceColors = new Map();
const $ = id => document.getElementById(id);
let frames = [], markers = [], session = "", cursor = 0, paused = false;
let referenceTime = Date.now()/1000, hover = null, refreshing = false, canStatus = "";
const span = () => Number($("window").value);
const clockFormat = new Intl.DateTimeFormat(undefined, {hour:"2-digit", minute:"2-digit", second:"2-digit", hour12:false, fractionalSecondDigits:3});
const wallTime = t => clockFormat.format(t*1000);
const fmt = value => Number(value.toFixed(3)).toString();

function element(tag, text) {
  const result = document.createElement(tag);
  if (text !== undefined) result.textContent = text;
  return result;
}
function sourceColor(name) {
  if (!sourceColors.has(name)) sourceColors.set(name, colors[sourceColors.size % colors.length]);
  return sourceColors.get(name);
}
function xBounds(w) {return [47, Math.max(48, w-12)];}
for (const [field, title, unit] of metrics) {
  const card = element("article"), head = element("h2", title);
  const canvas = element("canvas"), legend = element("div");
  canvas.className = "chart"; legend.className = "legend";
  canvas.setAttribute("aria-label", title + " over time");
  canvas.addEventListener("pointermove", e => {
    const rect = canvas.getBoundingClientRect(), [left, right] = xBounds(rect.width);
    const ratio = Math.max(0, Math.min(1, (e.clientX-rect.left-left)/(right-left)));
    hover = referenceTime - (1-ratio)*span();
    drawCharts();
  });
  canvas.addEventListener("pointerleave", () => {hover = null; drawCharts();});
  card.append(head, canvas, legend); $("charts").append(card);
  charts.set(field, {canvas, legend, unit});
}

function drawCharts() {
  const begin = referenceTime - span();
  for (const [field, {canvas, legend, unit}] of charts) {
    const w = canvas.clientWidth, h = canvas.clientHeight, dpr = window.devicePixelRatio || 1;
    const [left, right] = xBounds(w), top = 10, bottom = h-22;
    if (canvas.width !== Math.round(w*dpr) || canvas.height !== Math.round(h*dpr)) {
      canvas.width = Math.round(w*dpr); canvas.height = Math.round(h*dpr);
    }
    const ctx = canvas.getContext("2d");
    ctx.setTransform(dpr,0,0,dpr,0,0); ctx.clearRect(0,0,w,h);
    const lines = [...streams.values()].filter(s => s.field === field)
      .map(s => ({...s, visible:s.points.filter(p => p[1] >= begin && p[1] <= referenceTime)}));
    let lo = Infinity, hi = -Infinity;
    for (const line of lines) for (const [, , v] of line.visible) {
      lo = Math.min(lo,v); hi = Math.max(hi,v);
    }
    if (!Number.isFinite(lo)) {lo = 0; hi = 1;}
    const margin = Math.max((hi-lo)*0.08, Math.abs(hi)*0.005, 0.01);
    lo -= margin; hi += margin;
    const x = t => left + (t-begin)/span()*(right-left);
    const y = v => bottom - (v-lo)/(hi-lo)*(bottom-top);
    ctx.font = "11px monospace"; ctx.lineWidth = 1;
    for (let i=0; i<3; i++) {
      const v = lo+(hi-lo)*i/2;
      ctx.strokeStyle = "#334149"; ctx.beginPath(); ctx.moveTo(left,y(v)); ctx.lineTo(right,y(v)); ctx.stroke();
      ctx.fillStyle = "#a6b7c0"; ctx.textAlign = "right"; ctx.fillText(fmt(v),left-5,y(v)+4);
    }
    ctx.textAlign = "left"; ctx.fillText("−"+span()+" s",left,h-4);
    ctx.textAlign = "right"; ctx.fillText(paused ? "paused" : "now",right,h-4);
    // Collapse events in the same pixel for readability.
    const markerXs = new Set(markers.filter(m => m[1]>=begin).map(m => Math.round(x(m[1]))));
    ctx.strokeStyle = "#8b7960"; ctx.setLineDash([3,4]); ctx.beginPath();
    for (const pos of markerXs) {ctx.moveTo(pos,top); ctx.lineTo(pos,bottom);}
    ctx.stroke(); ctx.setLineDash([]);
    const entries = [];
    for (const {source,visible,points} of lines) {
      ctx.strokeStyle = sourceColor(source); ctx.fillStyle = ctx.strokeStyle; ctx.lineWidth = 1.8;
      ctx.beginPath();
      let last = -Infinity;
      for (const [,t,v] of visible) {
        if (t-last>5) {ctx.moveTo(x(t),y(v)); ctx.fillRect(x(t)-1,y(v)-1,2,2);}
        else ctx.lineTo(x(t),y(v));
        last = t;
      }
      ctx.stroke();
      const chosen = hover === null ? points.at(-1) : points.findLast(p => p[1] <= hover);
      if (!chosen) continue;
      const age = Math.max(0,(hover ?? referenceTime)-chosen[1]);
      const item = element("div", source+" · "+fmt(chosen[2])+" "+unit);
      item.className = "reading"+(age>5?" stale":""); item.style.borderColor = sourceColor(source);
      item.append(element("small",(age>5?"stale · ":"")+age.toFixed(1)+" s ago"));
      entries.push(item);
    }
    if (hover !== null && hover >= begin) {
      ctx.strokeStyle = "#c4d6df"; ctx.lineWidth = 1; ctx.beginPath(); ctx.moveTo(x(hover),top); ctx.lineTo(x(hover),bottom); ctx.stroke();
      ctx.textAlign = "center"; ctx.fillText(wallTime(hover),Math.max(left+38,Math.min(right-38,x(hover))),h-4);
    }
    if (!entries.length) entries.push(element("small","Waiting for readings"));
    legend.replaceChildren(...entries);
  }
}
function renderLog() {
  const term = $("filter").value.trim().toLowerCase();
  const selected = [];
  let matches = 0;
  for (let i=frames.length-1; i>=0; i--) {
    const [,t,f] = frames[i], id = "0x"+f.id.toString(16);
    const flags = [f.extended?"EXT":"STD", f.fd?"FD":"", f.brs?"BRS":"", f.remote?"RTR":"",f.esi?"ESI":"",f.error?"ERR":""].filter(Boolean).join(" ");
    const data = f.data.match(/../g)?.join(" ") || "";
    const detail = f.decoded ? JSON.stringify(f.decoded) : "";
    const values = [wallTime(t),f.interface,id,flags,f.length ?? f.data.length/2,data,detail];
    if (term && !values.join(" ").toLowerCase().includes(term)) continue;
    matches++;
    if (selected.length>=200) continue;
    const tr = element("tr"); tr.append(...values.map(v => element("td",v))); selected.push(tr);
  }
  $("frame-count").textContent = selected.length+" shown · "+matches+" matching · "+frames.length+" buffered";
  $("frames").replaceChildren(...selected);
  const items = markers.slice(-30).reverse().map(([,t,m]) => {
    const row = element("p"), {v, source, event, ...fields} = m;
    row.append(element("time",wallTime(t)), document.createTextNode(source+" · "+event+" "+(Object.keys(fields).length?JSON.stringify(fields):"")));
    return row;
  });
  $("markers").replaceChildren(...(items.length?items:[document.createTextNode("Waiting for test events")]));
}
function apply(update) {
  if (update.session !== session) {
    streams.clear(); sourceColors.clear(); frames=[]; markers=[]; session=update.session;
  }
  cursor=update.cursor; referenceTime=update.now; canStatus=update.status;
  frames=frames.concat(update.frames).slice(-2048);
  markers=markers.concat(update.markers).filter(m=>m[1]>=referenceTime-300).slice(-128);
  for (const {source,field,points} of update.series) {
    const key = JSON.stringify([source,field]);
    if (!streams.has(key)) streams.set(key,{source,field,points:[]});
    const s = streams.get(key);
    for (const p of points) {
      if (s.points.length && Math.floor(p[1]*2)===Math.floor(s.points.at(-1)[1]*2)) s.points.pop();
      s.points.push(p);
    }
  }
  for (const [key,s] of streams) {
    s.points=s.points.filter(p=>p[1]>=referenceTime-300);
    if (!s.points.length) streams.delete(key);
  }
  $("status").textContent=canStatus;
  drawCharts(); renderLog();
}
async function refresh() {
  if (paused || refreshing) return;
  refreshing=true;
  try {
    const response=await fetch("/api/live?after="+cursor+"&session="+session,{cache:"no-store",signal:AbortSignal.timeout(4000)});
    if (!response.ok) throw Error("request failed");
    const data=await response.json();
    if (!paused) apply(data);
  } catch {if (!paused) $("status").textContent="Coordinator offline · reconnecting…";}
  finally {refreshing=false;}
}
$("pause").onclick=()=>{
  paused=!paused; hover=null;
  $("pause").textContent=paused?"Resume view":"Pause view"; $("pause").setAttribute("aria-pressed",String(paused));
  $("status").textContent=paused?"View paused · coordinator still collecting":canStatus;
  if (!paused) refresh(); else drawCharts();
};
$("filter").addEventListener("input",renderLog); $("window").onchange=drawCharts;
window.addEventListener("resize",drawCharts); drawCharts(); refresh(); setInterval(refresh,750);
