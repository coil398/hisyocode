const notice = document.getElementById("error");
const progress = document.getElementById("startup-progress");
const pairing = document.getElementById("pair");
const submit = document.getElementById("pair-submit");

notice.hidden = true;
notice.textContent = "";
pairing.hidden = true;
progress.hidden = false;

import("./app.js").then(async app => {
  await app.start();
  submit.disabled = false;
}).catch(error => {
  console.error(error);
  notice.textContent = "ウェブアプリを読み込めません。再読み込みしてください。";
  notice.hidden = false;
  progress.hidden = true;
  pairing.hidden = false;
});
