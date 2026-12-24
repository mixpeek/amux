import docx
import openpyxl
from pptx import Presentation

w = openpyxl.Workbook()
for r in [["Candidate", "Stage", "Score"], ["Ada", "Screen", 7], ["Lin", "Onsite", 9], ["Total", None, "=SUM(C2:C3)"]]:
    w.active.append(r)
w.save("in.xlsx")
d = docx.Document()
d.add_paragraph("Alpha paragraph.")
d.add_paragraph("Beta paragraph.")
d.save("in.docx")
p = Presentation()
for t in ("Alpha", "Beta"):
    p.slides.add_slide(p.slide_layouts[5]).shapes.title.text = t
p.save("in.pptx")
