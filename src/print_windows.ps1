param([string]$PdfTestOutput = '')
# Internal LiteOffice printing script. All document content is data, never PowerShell code.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
if ($env:LITEOFFICE_PRINT_STDIN -eq '1') {
    $raw = @([regex]::Split([Console]::In.ReadToEnd(), "\r\n|\n|\r") | Where-Object { $_.Length -gt 0 })
} else {
    $manifest = $env:LITEOFFICE_PRINT_INPUT
    if (-not $manifest -or -not [IO.File]::Exists($manifest)) { throw 'Missing LiteOffice print input' }
    $raw = [IO.File]::ReadAllLines($manifest, [Text.Encoding]::UTF8)
}
$script:blocks = New-Object 'System.Collections.Generic.List[object]'
$landscape = $false
$marginMm = 16.5
$imageScale = "percent"
$showPageNumbers = $false
$seenSettings = $false
$previousWasBreak = $true
foreach ($line in $raw) {
    $fields = $line.Split('|')
    if ($fields[0] -eq 'P' -and $fields.Length -eq 1) {
        if ($previousWasBreak) { throw 'Page break must separate non-empty planned pages' }
        $script:blocks.Add([pscustomobject]@{Type='P'})
        $previousWasBreak = $true
        continue
    }
    if ($fields[0] -eq 'S' -and $fields.Length -in @(5, 9)) {
        if ($seenSettings) { throw 'Duplicate print settings record' }
        $seenSettings = $true
        $landscape = ($fields[1] -eq 'L')
        if ($fields[1] -notin @('P','L')) { throw 'Invalid page orientation' }
        $marginMm = [double]::Parse($fields[2], [Globalization.CultureInfo]::InvariantCulture)
        if ([double]::IsNaN($marginMm) -or $marginMm -lt 5 -or $marginMm -gt 40) { throw 'Invalid page margins' }
        $imageScale = $fields[3]
        if ($imageScale -notin @('original','fit','percent')) { throw 'Invalid print image scale mode' }
        if ($fields[4] -notin @('0','1')) { throw 'Invalid page number setting' }
        $showPageNumbers = ($fields[4] -eq '1')
        $marginsMm = @($marginMm, $marginMm, $marginMm, $marginMm)
        if ($fields.Length -eq 9) {
            # Left, right, top, bottom margins stored in the document itself.
            $marginsMm = @($fields[5..8] | ForEach-Object { [double]::Parse($_, [Globalization.CultureInfo]::InvariantCulture) })
            foreach ($value in $marginsMm) {
                if ([double]::IsNaN($value) -or $value -lt 5 -or $value -gt 80) { throw 'Invalid document margins' }
            }
        }
    } elseif ($fields[0] -eq 'F' -and $fields.Length -eq 2) {
        $json = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($fields[1]))
        $script:blocks.Add([pscustomobject]@{Type='F'; Paragraph=($json | ConvertFrom-Json)})
        $previousWasBreak = $false
    } elseif ($fields[0] -eq 'T' -and $fields.Length -eq 2) {
        $value = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($fields[1]))
        foreach ($paragraph in [regex]::Split($value.Replace("`t", '    '), "\r\n|\n|\r")) {
            $script:blocks.Add([pscustomobject]@{Type='T'; Text=$paragraph})
        }
        $previousWasBreak = $false
    } elseif ($fields[0] -eq 'R' -and $fields.Length -ge 3) {
        $count = [int]::Parse($fields[1], [Globalization.CultureInfo]::InvariantCulture)
        if ($count -lt 1 -or $count -gt 128 -or $fields.Length -ne ($count + 2)) { throw 'Invalid table row' }
        $cells = New-Object 'System.Collections.Generic.List[string]'
        for ($i = 0; $i -lt $count; $i++) {
            $cells.Add([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($fields[$i + 2])))
        }
        $script:blocks.Add([pscustomobject]@{Type='R'; Cells=$cells})
        $previousWasBreak = $false
    } elseif ($fields[0] -eq 'I' -and $fields.Length -eq 3) {
        $pct = [double]::Parse($fields[1], [Globalization.CultureInfo]::InvariantCulture)
        $bytes = [Convert]::FromBase64String($fields[2])
        if ($bytes.Length -gt 12582912) { throw 'Oversized image in print manifest' }
        $script:blocks.Add([pscustomobject]@{Type='I'; Bytes=$bytes; Width=[math]::Max(15,[math]::Min(100,$pct))})
        $previousWasBreak = $false
    } elseif ($fields[0] -eq 'D' -and $fields.Length -eq 4) {
        $w = [double]::Parse($fields[1], [Globalization.CultureInfo]::InvariantCulture)
        $h = [double]::Parse($fields[2], [Globalization.CultureInfo]::InvariantCulture)
        if ([double]::IsNaN($w) -or [double]::IsNaN($h) -or $w -le 0 -or $h -le 0 -or $w -gt 842 -or $h -gt 842) { throw 'Invalid sized image geometry' }
        $bytes = [Convert]::FromBase64String($fields[3])
        if ($bytes.Length -eq 0 -or $bytes.Length -gt 12582912) { throw 'Invalid sized image data' }
        $script:blocks.Add([pscustomobject]@{Type='D'; Bytes=$bytes; WidthPt=$w; HeightPt=$h})
        $previousWasBreak = $false
    } else {
        throw 'Invalid LiteOffice print manifest record'
    }
}
if (-not $seenSettings) { throw 'Missing print settings record' }
if ($script:blocks.Count -eq 0 -or $previousWasBreak) { throw 'Empty or unterminated print job' }
$script:font = [Drawing.Font]::new('Segoe UI', [single]10, [Drawing.FontStyle]::Regular)
$script:index = 0
$script:pageNumber = 0
$script:pending = New-Object 'System.Collections.Generic.Queue[string]'
$document = New-Object Drawing.Printing.PrintDocument
if ($PdfTestOutput) {
    if (-not [IO.Path]::IsPathRooted($PdfTestOutput) -or [IO.Path]::GetExtension($PdfTestOutput) -ne '.pdf' -or [IO.File]::Exists($PdfTestOutput)) {
        throw 'PDF regression output must be a new absolute .pdf path'
    }
    $document.PrinterSettings.PrinterName = 'Microsoft Print to PDF'
    if (-not $document.PrinterSettings.IsValid) { throw 'Microsoft Print to PDF is unavailable for this regression test' }
    $document.PrinterSettings.PrintToFile = $true
    $document.PrinterSettings.PrintFileName = $PdfTestOutput
    $document.PrintController = New-Object Drawing.Printing.StandardPrintController
}
$document.DocumentName = 'LiteOffice document (approximate layout)'
$document.DefaultPageSettings.PaperSize = [Drawing.Printing.PaperSize]::new('A4',827,1169)
$document.DefaultPageSettings.Landscape = $landscape
# Printer units are hundredths of an inch, not millimetres.
$marginLeft, $marginRight, $marginTop, $marginBottom = @($marginsMm | ForEach-Object { [int][math]::Round($_ * 100.0 / 25.4) })
$document.DefaultPageSettings.Margins = [Drawing.Printing.Margins]::new($marginLeft,$marginRight,$marginTop,$marginBottom)
# One width set per table, measured from every row of that table. Measuring each
# row on its own made the vertical borders jump from row to row, which read as a
# broken table in the print preview.
function Measure-TableWidths($graphics, [int]$start) {
    $cellCount = $script:blocks[$start].Cells.Count
    $available = [single][math]::Max(1, $script:printableWidth)
    $minimumWidth = if ($cellCount -gt 8) { [single]16 } else { [single]34 }
    $natural = New-Object 'double[]' $cellCount
    $rows = New-Object 'System.Collections.Generic.List[object]'
    for ($scan = $start; $scan -lt $script:blocks.Count; $scan++) {
        $candidate = $script:blocks[$scan]
        if ($candidate.Type -ne 'R' -or $candidate.Cells.Count -ne $cellCount) { break }
        $rows.Add($candidate)
        for ($index = 0; $index -lt $cellCount; $index++) {
            if ($index -eq 0 -and $cellCount -gt 1) { continue }
            $measured = [double]$graphics.MeasureString([string]$candidate.Cells[$index], $script:font).Width + 14.0
            if ($measured -gt $natural[$index]) { $natural[$index] = $measured }
        }
    }
    $desired = New-Object 'System.Collections.Generic.List[double]'
    for ($index = 0; $index -lt $cellCount; $index++) {
        if ($index -eq 0 -and $cellCount -gt 1) { $desired.Add(28.0); continue }
        $capped = [math]::Min($available * 0.45, $natural[$index])
        $desired.Add([double][math]::Max($minimumWidth, $capped))
    }
    $total = 0.0
    foreach ($value in $desired) { $total += $value }
    if ($total -le 0) { $total = $available }
    $scale = $available / $total
    $widths = New-Object 'System.Collections.Generic.List[double]'
    foreach ($value in $desired) { $widths.Add([double]($value * $scale)) }
    foreach ($row in $rows) {
        $row | Add-Member -NotePropertyName Widths -NotePropertyValue $widths -Force
    }
    return $widths
}

# Formatted paragraphs. Lengths in the manifest are points; the page is drawn in
# hundredths of an inch.
$script:unit = 100.0 / 72.0
$script:richLines = New-Object 'System.Collections.Generic.Queue[object]'
$script:richAfter = 0.0
$script:fontCache = @{}
# Unlike @{}, this table tells "Word" from "word": their widths differ.
$script:widthCache = [Collections.Hashtable]::new([StringComparer]::Ordinal)
$script:textFormat = [Drawing.StringFormat]::new([Drawing.StringFormat]::GenericTypographic)
$script:textFormat.FormatFlags = $script:textFormat.FormatFlags -bor [Drawing.StringFormatFlags]::MeasureTrailingSpaces -bor [Drawing.StringFormatFlags]::NoWrap
function Get-RichFont([string]$name, [double]$size, [bool]$bold, [bool]$italic, [bool]$underline, [bool]$strike) {
    if (-not $name) { $name = 'Segoe UI' }
    $key = "$name|$size|$bold|$italic|$underline|$strike"
    if (-not $script:fontCache.ContainsKey($key)) {
        $style = [Drawing.FontStyle]::Regular
        if ($bold) { $style = $style -bor [Drawing.FontStyle]::Bold }
        if ($italic) { $style = $style -bor [Drawing.FontStyle]::Italic }
        if ($underline) { $style = $style -bor [Drawing.FontStyle]::Underline }
        if ($strike) { $style = $style -bor [Drawing.FontStyle]::Strikeout }
        $created = [Drawing.Font]::new($name, [single]$size, $style, [Drawing.GraphicsUnit]::Point)
        $em = $created.FontFamily.GetEmHeight($style)
        $script:fontCache[$key] = [pscustomobject]@{
            Key = $key
            Font = $created
            Ascent = $created.FontFamily.GetCellAscent($style) * $size * $script:unit / $em
            Height = $created.FontFamily.GetLineSpacing($style) * $size * $script:unit / $em
        }
    }
    return $script:fontCache[$key]
}
function Measure-RichText($graphics, $font, [string]$text) {
    $key = $font.Key + '|' + $text
    if (-not $script:widthCache.ContainsKey($key)) {
        $script:widthCache[$key] = [double]$graphics.MeasureString($text, $font.Font, [Drawing.PointF]::Empty, $script:textFormat).Width
    }
    return $script:widthCache[$key]
}
function Add-RichLine($state, [bool]$last) {
    $parts = $state.Parts
    $end = $parts.Count
    while ($end -gt 0 -and $parts[$end - 1].Space) { $end-- }
    $height = 0.0; $ascent = 0.0
    foreach ($part in $parts) {
        $height = [math]::Max($height, $part.Font.Height)
        $ascent = [math]::Max($ascent, $part.Font.Ascent)
    }
    if ($parts.Count -eq 0) { $height = $state.Mark.Height; $ascent = $state.Mark.Ascent }
    $natural = $height
    if ($state.Paragraph.line -gt 0) {
        $fixed = $state.Paragraph.line / 20.0 * $script:unit
        switch ($state.Paragraph.line_rule) {
            'Auto' { $height = $natural * $state.Paragraph.line / 240.0 }
            'AtLeast' { $height = [math]::Max($natural, $fixed) }
            'Exact' { $height = $fixed }
        }
    }
    $right = if ($end -gt 0) { $parts[$end - 1].X + $parts[$end - 1].Width } else { $state.Start }
    $free = [math]::Max(0.0, $state.Limit - $right)
    $shift = 0.0; $extra = 0.0
    $alignment = $state.Paragraph.alignment
    if ($alignment -eq 'Center') { $shift = $free / 2 }
    elseif ($alignment -eq 'Right') { $shift = $free }
    elseif ($alignment -eq 'Justify' -and -not $last -and -not $state.HasTab) {
        $spaces = 0
        for ($i = 0; $i -lt $end; $i++) { if ($parts[$i].Space) { $spaces++ } }
        if ($spaces -gt 0) { $extra = $free / $spaces }
    }
    for ($i = 0; $i -lt $end; $i++) {
        $parts[$i].X += $shift
        if ($parts[$i].Space) { $shift += $extra }
    }
    if ($state.Label) { $parts.Add($state.Label); $state.Label = $null }
    $state.Lines.Add([pscustomobject]@{
        Parts = $parts; Height = $height; Baseline = $ascent + $height - $natural; Gap = $state.Gap
    })
    $state.Gap = 0.0
    $state.Parts = New-Object 'System.Collections.Generic.List[object]'
    $state.HasTab = $false
    $state.Start = $state.Left
    $state.X = $state.Left
}
function Format-RichParagraph($graphics, $paragraph, [double]$width) {
    $left = [math]::Max(0.0, $paragraph.left * $script:unit)
    $first = [math]::Max(0.0, $left + $paragraph.first_line * $script:unit)
    $mark = Get-RichFont $paragraph.mark_font $paragraph.mark_size $false $false $false $false
    $state = [pscustomobject]@{
        Paragraph = $paragraph; Mark = $mark; Label = $null; HasTab = $false
        Left = $left; Start = $first; X = $first
        Limit = [math]::Max($left + 36.0, $width - [math]::Max(0.0, $paragraph.right * $script:unit))
        Gap = [math]::Max($script:richAfter, $paragraph.before * $script:unit)
        Parts = (New-Object 'System.Collections.Generic.List[object]')
        Lines = (New-Object 'System.Collections.Generic.List[object]')
    }
    $script:richAfter = $paragraph.after * $script:unit
    if ($paragraph.label) {
        $labelWidth = Measure-RichText $graphics $mark $paragraph.label
        $state.Label = [pscustomobject]@{ Text = $paragraph.label; Font = $mark; X = $first; Width = $labelWidth; Space = $false; Color = $null }
        $state.X = [math]::Max($left, $first + $labelWidth + 4)
        if ($paragraph.first_line -ge 0) { $state.X = $first + $labelWidth + 4 }
        $state.Start = $state.X
    }
    # A word may be split between runs, so it is placed only once complete.
    $word = New-Object 'System.Collections.Generic.List[object]'
    $placeWord = {
        if ($word.Count -gt 0) {
            $wordWidth = 0.0
            foreach ($piece in $word) { $wordWidth += $piece.Width }
            if ($state.X + $wordWidth -gt $state.Limit + 0.5 -and $state.Parts.Count -gt 0) { Add-RichLine $state $false }
            foreach ($piece in $word) {
                $piece.X = $state.X
                $state.Parts.Add($piece)
                $state.X += $piece.Width
            }
            $word.Clear()
        }
    }
    foreach ($run in $paragraph.runs) {
        $font = Get-RichFont $run.font $run.size $run.bold $run.italic $run.underline $run.strike
        foreach ($match in [regex]::Matches([string]$run.text, "\n|\t| |[^\n\t ]+")) {
            $text = $match.Value
            if ($text -eq "`n") { . $placeWord; Add-RichLine $state $true; continue }
            if ($text -eq "`t") {
                . $placeWord
                $stop = $null
                foreach ($tab in $paragraph.tabs) {
                    if ($tab * $script:unit -gt $state.X + 1) { $stop = $tab * $script:unit; break }
                }
                if ($null -eq $stop) { $stop = ([math]::Floor(($state.X + 1) / 50.0) + 1) * 50.0 }
                if ($stop -gt $state.Limit) { $stop = $state.X + (Measure-RichText $graphics $font ' ') * 4 }
                $state.Parts.Add([pscustomobject]@{ Text = ''; Font = $font; X = $state.X; Width = $stop - $state.X; Space = $false; Color = $null })
                $state.X = $stop
                $state.HasTab = $true
                continue
            }
            $partWidth = Measure-RichText $graphics $font $text
            if ($text -eq ' ') {
                . $placeWord
                $state.Parts.Add([pscustomobject]@{ Text = $text; Font = $font; X = $state.X; Width = $partWidth; Space = $true; Color = $run.color })
                $state.X += $partWidth
                continue
            }
            # A word longer than a line is cut into pieces that fit.
            while ($partWidth -gt $state.Limit - $state.Left -and $text.Length -gt 1) {
                . $placeWord
                $count = [math]::Max(1, [math]::Min($text.Length - 1, [int][math]::Floor($text.Length * ($state.Limit - $state.Left) / $partWidth) - 1))
                $chunk = $text.Substring(0, $count)
                $word.Add([pscustomobject]@{ Text = $chunk; Font = $font; X = 0.0; Width = (Measure-RichText $graphics $font $chunk); Space = $false; Color = $run.color })
                . $placeWord
                $text = $text.Substring($count)
                $partWidth = Measure-RichText $graphics $font $text
            }
            $word.Add([pscustomobject]@{ Text = $text; Font = $font; X = 0.0; Width = $partWidth; Space = $false; Color = $run.color })
        }
    }
    . $placeWord
    Add-RichLine $state $true
    return ,$state.Lines
}

$onBegin = [Drawing.Printing.PrintEventHandler] {
    param($sender,$e)
    $script:index = 0
    $script:pageNumber = 0
    $script:pending.Clear()
    $script:richLines.Clear()
    $script:richAfter = 0.0
}
$document.add_BeginPrint($onBegin)
$onPage = [Drawing.Printing.PrintPageEventHandler] {
    param($sender,$e)
    $g = $e.Graphics
    # Some printer drivers retain their own MarginBounds after the print dialog.
    # Use the manifest margin against the physical page so PDF output matches the UI.
    $bounds = [Drawing.Rectangle]::new($marginLeft, $marginTop,
        [math]::Max(1, $e.PageBounds.Width - $marginLeft - $marginRight),
        [math]::Max(1, $e.PageBounds.Height - $marginTop - $marginBottom))
    $lineHeight = [math]::Max(1,[math]::Ceiling($script:font.GetHeight($g) * 1.24))
    $y = [single]$bounds.Top
    # Reserve a footer line before laying out content; the footer never overlaps a picture.
    $footerSpace = if ($showPageNumbers) { [single]30 } else { [single]0 }
    $maxY = [single]($bounds.Bottom - $footerSpace)
    $script:pageNumber++
    $width = [single]$bounds.Width
    $script:printableWidth = $width
    $pageHasContent = $false
    while ($true) {
        if ($script:pending.Count -gt 0) {
            if ($y + $lineHeight -gt $maxY) { break }
            $part = $script:pending.Dequeue()
            $g.DrawString($part, $script:font, [Drawing.Brushes]::Black, [single]$bounds.Left, $y)
            $y += $lineHeight
            $pageHasContent = $true
            continue
        }
        if ($script:richLines.Count -gt 0) {
            $line = $script:richLines.Peek()
            # Paragraph spacing is not carried over to the top of a new page.
            $gap = if ($pageHasContent) { $line.Gap } else { 0.0 }
            if ($pageHasContent -and $y + $gap + $line.Height -gt $maxY) { break }
            [void]$script:richLines.Dequeue()
            $baseline = $y + $gap + $line.Baseline
            foreach ($part in $line.Parts) {
                if ($part.Text.Length -eq 0) { continue }
                $color = if ($part.Color) { [Drawing.Color]::FromArgb($part.Color[0], $part.Color[1], $part.Color[2]) } else { [Drawing.Color]::Black }
                $brush = [Drawing.SolidBrush]::new($color)
                try {
                    $g.DrawString($part.Text, $part.Font.Font, $brush, [single]($bounds.Left + $part.X), [single]($baseline - $part.Font.Ascent), $script:textFormat)
                } finally { $brush.Dispose() }
            }
            $y = [single]($y + $gap + $line.Height)
            $pageHasContent = $true
            continue
        }
        if ($script:index -ge $script:blocks.Count) { break }
        $item = $script:blocks[$script:index]
        if ($item.Type -eq 'F') {
            $script:index++
            foreach ($line in (Format-RichParagraph $g $item.Paragraph $width)) { $script:richLines.Enqueue($line) }
            continue
        }
        $script:richAfter = 0.0
        if ($item.Type -eq 'P') {
            $script:index++
            if ($pageHasContent) { break }
            continue
        }
        if ($item.Type -eq 'T') {
            $script:index++
            $remaining = [string]$item.Text
            if ($remaining.Length -eq 0) { $script:pending.Enqueue(''); continue }
            while ($remaining.Length -gt 0) {
                $lo=1; $hi=$remaining.Length; $fit=1
                while ($lo -le $hi) {
                    $mid = [int](($lo+$hi)/2)
                    if ($g.MeasureString($remaining.Substring(0,$mid),$script:font).Width -le $width) {
                        $fit=$mid; $lo=$mid+1
                    } else { $hi=$mid-1 }
                }
                if ($fit -lt $remaining.Length) {
                    $space = $remaining.LastIndexOf(' ', $fit-1, $fit)
                    if ($space -gt 0) { $fit=$space+1 }
                }
                $script:pending.Enqueue($remaining.Substring(0,$fit).TrimEnd())
                $remaining = $remaining.Substring($fit)
            }
            continue
        }
        if ($item.Type -eq 'R') {
            $cellCount = $item.Cells.Count
            if ($cellCount -eq 0) { $script:index++; continue }
            $cellWidths = $item.Widths
            if (-not $cellWidths) { $cellWidths = Measure-TableWidths $g $script:index }
            $rowHeight = [single]($lineHeight + 10)
            for ($cellIndex = 0; $cellIndex -lt $cellCount; $cellIndex++) {
                $cellWidth = [single]$cellWidths[$cellIndex]
                $measured = $g.MeasureString([string]$item.Cells[$cellIndex], $script:font, [int][math]::Max(1, $cellWidth - 8))
                $rowHeight = [single][math]::Max($rowHeight, $measured.Height + 10)
            }
            if ($y + $rowHeight -gt $maxY -and $y -gt $bounds.Top) { break }
            $pen = [Drawing.Pen]::new([Drawing.Color]::Black, [single]1)
            try {
                $cellX = [single]$bounds.Left
                for ($cellIndex = 0; $cellIndex -lt $cellCount; $cellIndex++) {
                    $cellWidth = [single]$cellWidths[$cellIndex]
                    $rect = [Drawing.RectangleF]::new($cellX, $y, $cellWidth, $rowHeight)
                    $g.DrawRectangle($pen, $rect.X, $rect.Y, $rect.Width, $rect.Height)
                    $g.DrawString([string]$item.Cells[$cellIndex], $script:font, [Drawing.Brushes]::Black,
                        [Drawing.RectangleF]::new($rect.X + 4, $rect.Y + 4, $rect.Width - 8, $rect.Height - 8))
                    $cellX += $cellWidth
                }
            } finally { $pen.Dispose() }
            $y += $rowHeight + 4
            $pageHasContent = $true
            $script:index++
            continue
        }
        if ($item.Type -in @('I', 'D')) {
            $stream = [IO.MemoryStream]::new([byte[]]$item.Bytes, $false)
            try {
                $pic = [Drawing.Image]::FromStream($stream)
                try {
                    # Graphics are measured in hundredths of an inch for PrintDocument.
                    # 'Original size' uses embedded DPI; 'fit' fills the printable width;
                    # 'percent' reproduces the user's Width% value.
                    $dpiX = [single]$pic.HorizontalResolution
                    if ($dpiX -lt 1 -or [single]::IsNaN($dpiX) -or [single]::IsInfinity($dpiX)) { $dpiX = 96 }
                    $nativeW = [single]($pic.Width * 100.0 / $dpiX)
                    if ($item.Type -eq 'D') {
                        $w = [single]($item.WidthPt * 100.0 / 72.0)
                    } elseif ($imageScale -eq 'original') {
                        $w = [single][math]::Min($width, $nativeW)
                    } elseif ($imageScale -eq 'fit') {
                        $w = [single]$width
                    } else {
                        $w = [single]($width * $item.Width / 100.0)
                    }
                    $w = [single][math]::Max(1.0, [math]::Min($width, $w))
                    $h = if ($item.Type -eq 'D') {
                        [single]($w * $item.HeightPt / $item.WidthPt)
                    } else { [single]($w * $pic.Height / $pic.Width) }
                    $availableHeight = [single]($maxY - $bounds.Top - 12)
                    if ($h -gt $availableHeight) { $w *= $availableHeight / $h; $h = $availableHeight }
                    if ($y + $h -gt $maxY -and $y -gt $bounds.Top) { break }
                    $g.DrawImage($pic, [single]$bounds.Left, $y, $w, $h)
                    $y += $h + 12
                    $pageHasContent = $true
                } finally { $pic.Dispose() }
            } finally { $stream.Dispose() }
            $script:index++
            continue
        }
        $script:index++
    }
    if ($showPageNumbers) {
        $footerText = "Page $($script:pageNumber)"
        $footerFont = [Drawing.Font]::new('Segoe UI', [single]8, [Drawing.FontStyle]::Regular)
        try {
            $footerBounds = [Drawing.RectangleF]::new([single]$bounds.Left, [single]($bounds.Bottom - 15), [single]$width, [single]20)
            $alignment = New-Object Drawing.StringFormat
            try {
                $alignment.Alignment = [Drawing.StringAlignment]::Far
                $g.DrawString($footerText, $footerFont, [Drawing.Brushes]::DimGray, $footerBounds, $alignment)
            } finally { $alignment.Dispose() }
        } finally { $footerFont.Dispose() }
    }
    $e.HasMorePages = ($script:index -lt $script:blocks.Count -or $script:pending.Count -gt 0 -or $script:richLines.Count -gt 0)
}
$document.add_PrintPage($onPage)
if ($PdfTestOutput) {
    try {
        $document.Print()
        Write-Output 'LITEOFFICE_PRINT_RESULT:printed'
    } finally {
        $document.Dispose()
        $script:font.Dispose()
    }
    return
}
$preview = New-Object System.Windows.Forms.PrintPreviewDialog
$preview.Document = $document
$preview.Width = 1100
$preview.Height = 850
$dialog = New-Object System.Windows.Forms.PrintDialog
$dialog.UseEXDialog = $true
$dialog.Document = $document
try {
    # Closing preview without printing is valid. The system dialog then selects a printer.
    [void]$preview.ShowDialog()
    if ($dialog.ShowDialog() -eq [Windows.Forms.DialogResult]::OK) {
        $document.Print()
        Write-Output 'LITEOFFICE_PRINT_RESULT:printed'
    } else {
        Write-Output 'LITEOFFICE_PRINT_RESULT:cancelled'
    }
} finally {
    $preview.Dispose()
    $dialog.Dispose()
    $document.Dispose()
    $script:font.Dispose()
}
