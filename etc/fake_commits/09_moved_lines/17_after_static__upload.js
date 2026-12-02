const form = document.querySelector("#upload");
form.addEventListener("submit", async (event) => {
  event.preventDefault();
  const response = await fetch("/upload", { method: "POST", body: new FormData(form) });
  if (!response.ok) {
    alert(`Upload failed: ${response.status}`);
  }
});
