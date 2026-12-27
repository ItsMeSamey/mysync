"""Keep the Centeral Android foreground in sync with the desktop mark."""
import xml.etree.ElementTree as ET
from pathlib import Path

here = Path(__file__).resolve().parent
res = here.parent / "android/account/app/src/main/res"
mark = ET.parse(here / "centeral.svg").getroot().find("{http://www.w3.org/2000/svg}path")
path = res / "drawable/centeral_mark.xml"
android = "http://schemas.android.com/apk/res/android"
ET.register_namespace("android", android)
tree = ET.parse(path)
tree.find("path").set(f"{{{android}}}pathData", mark.attrib["d"])
path.write_text(ET.tostring(tree.getroot(), encoding="unicode") + "\n")
