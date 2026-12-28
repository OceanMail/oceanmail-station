// OceanMail Station display: "Pair device" (station #784). Served on the
// loopback listener only, for the Station's own screen. It sends no
// Authorization header: a loopback request without one counts as the
// Station's display and can make, read and cancel codes, nothing else. A
// device paired this way can do nothing until an administrator approves it.
"use strict";

document.addEventListener("DOMContentLoaded", () => {
  const codes = pairingCodes({
    listId: "codes",
    errorId: "codes-error",
    token: () => null,
    onRefused: (status) => say("codes-error", "The Station refused this screen (" + status + "). Open this page on the Station itself."),
  });
  const pairButton = $("pair-device");
  pairButton.addEventListener("click", async () => {
    pairButton.disabled = true;
    await codes.create();
    pairButton.disabled = false;
  });
});
