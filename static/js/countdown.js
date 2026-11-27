// Counts down the seconds sent by the server, then reloads to show what unlocked.
const span = document.getElementById("time-left");
if (span) {
  const target = Date.now() + Number(span.dataset.seconds) * 1000;
  const pad = (n) => String(n).padStart(2, "0");
  const tick = () => {
    const left = Math.max(0, Math.round((target - Date.now()) / 1000));
    span.textContent = `${pad(Math.floor(left / 3600))}:${pad(Math.floor((left % 3600) / 60))}:${pad(left % 60)}`;
    if (left === 0) {
      clearInterval(timer);
      setTimeout(() => location.reload(), 1500);
    }
  };
  const timer = setInterval(tick, 1000);
  tick();
}
