function Pandoc(doc)
  local summary = pandoc.List()
  local in_summary = false

  for _, block in ipairs(doc.blocks) do
    if block.t == "Header" and block.level == 1 then
      if in_summary then
        break
      end
      in_summary = pandoc.utils.stringify(block.content) == "Summary"
    elseif in_summary then
      summary:insert(block)
    end
  end

  return pandoc.Pandoc(summary)
end
