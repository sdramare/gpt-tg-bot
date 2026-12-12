resource "aws_dynamodb_table" "updates" {
  name           = "${var.function_name}-updates"
  billing_mode   = "PROVISIONED"
  read_capacity  = 1
  write_capacity = 5
  hash_key       = "update_id"
  tags           = var.lambda_tags

  attribute {
    name = "update_id"
    type = "N"
  }

  ttl {
    attribute_name = "expires_at"
    enabled        = true
  }
}

resource "aws_iam_role_policy" "claim_updates" {
  role = aws_iam_role.lambda.id
  name = "${var.function_name}-claim-updates"
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect   = "Allow"
      Action   = "dynamodb:PutItem"
      Resource = aws_dynamodb_table.updates.arn
    }]
  })
}
