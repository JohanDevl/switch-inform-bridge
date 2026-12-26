#!/usr/bin/env python3
"""Regenerate the anonymised GS810EMX table fixtures.

Layout follows the EMx pages shipped with py-netgear-plus (Apache-2.0,
pages/GS110EMX) and the GS810EMX firmware 1.7.1.3 difference: rows of
interface_stats.html have no class="portID". All values are invented.

    python3 -I crates/backend-netgear-plus/fixtures/gen_fixtures.py
"""
from pathlib import Path

OUT = Path(__file__).resolve().parent / "gs810emx"
TOKEN = "fixturetokenaaaaaaaaaaaaaaaaaaaaaaa"

# port: (description, status, linked speed)
STATUS = {1: ("uplink", "Up", "10G Full"), 2: ("", "Up", "100M Full"), 3: ("", "Up", "1000M Full")}
# port: (rx, tx, crc)
STATS = {1: (912345678901, 98765432109, 0), 2: (123456, 654321, 0), 3: (55555555555, 4444444444, 3)}


def port_settings() -> str:
    rows = []
    for p in range(1, 11):
        desc, status, speed = STATUS.get(p, ("", "Down", "No Speed"))
        rows.append(f"""              <tr class="portID">
                <td class="def firstCol def_center"><input class="checkbox" type="checkbox" name="checkbox" rownumber="" value="checked">
                <input type="hidden" name="Gambit" value="{TOKEN}">
                </td>
                <td class="def firstCol" sel="text">{p}
                <input type="hidden" name="PORT_NO" value="{p}" >
                </td>
                <td class="def" sel="input">{desc}</td>
                <td class="def" sel="plain">{status}</td>
                <td class="def" id="an" sel="select">Auto
                <input type="hidden" name="PHYSICAL_MODE" value="1" >
                </td>
                <td class="def" sel="plain">{speed}</td>
                <td class="def" id="fc" sel="select">Disable
                <input type="hidden" name="FLOW_CONTROL_MODE" value="1" >
                </td>
                <td class="def" sel="plain">9198</td>
              </tr>""")
    return f"""<!DOCTYPE HTML>
<html>
<head>
<title>Port Status</title>
<meta http-equiv="Content-Type" content="text/html; charset=utf-8">
</head>
<body>
<form method="post" action="/iss/specific/port_settings.html">
<input type="hidden" name="Gambit" value="{TOKEN}">
<input type="hidden" name="PORT_NO" value="">
<table class="detailsAreaContainer">
  <tr>
    <td>
            <table class="tableStyle" id="tbl1" style="width:600px;">
              <tr>
                <td class="def_TH spacer4Percent def_center"><input type="checkbox" name="checkALL" value="notchecked" /></td>
                <td class="def_TH">Port</td>
                <td class="def_TH spacer50Percent">Port Description</td>
                <td class="def_TH spacer40Percent">Port Status</td>
                <td class="def_TH spacer22Percent">Speed</td>
                <td class="def_TH spacer50Percent">Linked Speed</td>
                <td class="def_TH spacer22Percent">Flow Control</td>
                <td class="def_TH spacer22Percent">Max MTU</td>
              </tr>
{chr(10).join(rows)}
            </table>
    </td>
  </tr>
</table>
</form>
</body>
</html>
"""


def interface_stats() -> str:
    rows = []
    for p in range(1, 11):
        rx, tx, crc = STATS.get(p, (0, 0, 0))
        rows.append(f"""        <tr>
          <td class="def firstCol" sel="text">{p}</td>
          <td class="def" sel="text">{rx}</td>
          <td class="def" sel="text">{tx}</td>
          <td class="def" sel="text">{crc}</td>
        </tr>""")
    return f"""<!DOCTYPE HTML>
<html>
<head>
<title>Port Statistics</title>
<meta http-equiv="Content-Type" content="text/html; charset=utf-8">
</head>
<body>
<form method="post" action="/iss/specific/interface_stats.html">
<input type="hidden" name="Gambit" value="{TOKEN}">
<input type="hidden" name="ClearCounters" value="">
</form>
<table class="detailsAreaContainer">
  <tr>
    <td>
      <table class="tableStyle" id="tbl1" style="width:745px;">
        <tr>
          <td class="def_TH">Port</td>
          <td class="def_TH spacer30Percent">Bytes Received</td>
          <td class="def_TH spacer30Percent">Bytes Sent</td>
          <td class="def_TH spacer30Percent">CRC Error Packets</td>
        </tr>
{chr(10).join(rows)}
      </table>
    </td>
  </tr>
</table>
</body>
</html>
"""


OUT.mkdir(exist_ok=True)
(OUT / "port_settings.html").write_text(port_settings())
(OUT / "interface_stats.html").write_text(interface_stats())
print("written to", OUT)
